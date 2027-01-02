//! Poll loop: read managed rooms through the `agent-kakao-driver`, dedupe,
//! and write one `kakao-msg/v1` envelope file per new message onto the sync
//! bus.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{ChatConfig, Config};
use crate::cycle_record::{self, CycleEntry, CycleKind, CycleOutcome, CycleSummary};
use crate::files::{self, RoomFileUi};
use crate::kakao::{self, KakaoClient, RawMessage};
use crate::state::{self, ManualState, RoomCycleCount, RoomsFailing, RuntimeInfo};

pub(crate) mod filing;

pub const RING_CAPACITY: usize = 400;
pub const HEARTBEAT_INTERVAL_SECONDS: u64 = 60;
/// A blocked cycle (a chats-tab guard block, or a failed
/// `resolve` before the daily claim) retries after 1 minute, doubling to 15.
/// The 5 s retry this replaces wrote hundreds of block and claim lines a day.
const BLOCK_RETRY_MIN: Duration = Duration::from_secs(60);
const BLOCK_RETRY_MAX: Duration = Duration::from_secs(900);
/// Attempts for the chats-tab guard (cycle-start and per-room) before a
/// transient KakaoTalk accessibility stall is treated as a blocked
/// collection. osascript calls in the guard already carry a 15s timeout, so
/// one stall is a 15-60s hiccup, not a reason to throw away an in-progress
/// cycle (each room read costs 100-200s).
const GUARD_ATTEMPTS: u32 = 3;
const GUARD_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Waits before re-reading a room whose `open` found KakaoTalk not
/// frontmost (`[NOT_FRONTMOST]`); after the last the cycle blocks.
const FOCUS_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

// ---------------------------------------------------------------------------
// Dedupe store: per-room rolling hash ring, a per-room high-water mark
// (newest captured sent_at) and a resume point after a dated write failure,
// persisted to state/dedupe.json

#[derive(Debug, Default)]
pub struct DedupeStore {
    origins: HashMap<String, String>,
    retry: HashMap<String, Vec<String>>,
    /// room name -> hashes, newest first.
    rings: HashMap<String, VecDeque<String>>,
    /// room name -> newest ISO `sent_at` successfully captured for that room.
    /// Messages strictly below the mark are treated as already collected
    /// even when their hash has left the bounded ring, so suppression does
    /// not depend solely on ring residency. Messages at the
    /// mark are not suppressed: Kakao's minute-precision timestamps mean a
    /// genuinely new message can share the exact `sent_at` of the last one
    /// captured.
    high_water: HashMap<String, String>,
    resume: HashMap<String, Resume>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Resume {
    key: String,
    sent_at: String,
    /// Empty sorts before every timestamp when the room had no mark.
    mark: String,
}

#[derive(Default, Serialize, Deserialize)]
struct DedupeFile {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    origins: HashMap<String, String>,
    rings: HashMap<String, Vec<String>>,
    #[serde(default)]
    high_water: HashMap<String, String>,
    #[serde(default)]
    resume: HashMap<String, Resume>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    retry: HashMap<String, Vec<String>>,
}

/// Newest-first per-room hash lists, at most `RING_CAPACITY` each.
fn bounded_lists(lists: HashMap<String, Vec<String>>) -> HashMap<String, VecDeque<String>> {
    lists
        .into_iter()
        .map(|(room, hashes)| {
            let mut list: VecDeque<String> = hashes.into_iter().collect();
            list.truncate(RING_CAPACITY);
            (room, list)
        })
        .collect()
}

fn plain_lists(lists: &HashMap<String, VecDeque<String>>) -> HashMap<String, Vec<String>> {
    lists
        .iter()
        .map(|(room, list)| (room.clone(), list.iter().cloned().collect()))
        .collect()
}

/// Push `hash` to the front of a newest-first list, dropping the oldest past
/// `RING_CAPACITY`. Returns false when the hash is already there.
fn push_bounded(list: &mut VecDeque<String>, hash: &str) -> bool {
    if list.iter().any(|h| h == hash) {
        return false;
    }
    list.push_front(hash.to_string());
    list.truncate(RING_CAPACITY);
    true
}

pub(crate) fn renamed_dedupe(dir: &Path, old: &str, new: &str) -> Result<String, String> {
    use crate::room_rename::*;
    let mut file: DedupeFile = read(&dir.join("dedupe.json"))?;
    move_key(&mut file.rings, old, new)?;
    move_key(&mut file.high_water, old, new)?;
    move_key(&mut file.retry, old, new)?;
    move_key(&mut file.resume, old, new)?;
    move_origin(&mut file.origins, old, new)?;
    encode(&file)
}

impl DedupeStore {
    /// Offline recovery needs the same identities without consuming a
    /// resume point or updating the live rings.
    pub(crate) fn for_recovery(room: &str, origin: Option<&str>) -> Self {
        let mut store = Self::default();
        if let Some(origin) = origin {
            store.origins.insert(room.to_owned(), origin.to_owned());
        }
        store
    }

    /// Read only the original title. The live loader can log or move a
    /// corrupt snapshot, neither of which is safe during a preview.
    pub(crate) fn for_import(dir: &Path, room: &str) -> Result<Self, String> {
        let error = "Cannot read dedupe.json. Check the state folder and restore valid state.";
        let file = match crate::atomic_file::open_regular(&dir.join("dedupe.json")) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(error.into()),
        };
        let saved: DedupeFile =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| error)?;
        Ok(Self::for_recovery(
            room,
            saved.origins.get(room).map(String::as_str),
        ))
    }

    pub fn load(state_dir: &Path) -> Result<Self, String> {
        let Some(file) = crate::atomic_file::load_snapshot::<DedupeFile>(
            state_dir,
            "dedupe.json",
            "Checking existing messages before filing",
        )?
        else {
            return Ok(Self::default());
        };
        // Preserve historical retry evidence moved by a rename. Live retry
        // decisions still use the dated resume point exclusively.
        let mut retry = file.retry;
        let dropped: usize = retry
            .iter()
            .filter(|(k, _)| !file.origins.contains_key(*k))
            .map(|(_, v)| v.len())
            .sum();
        retry.retain(|k, _| file.origins.contains_key(k));
        if dropped > 0 {
            state::log_line(
                state_dir,
                &format!("dedupe: dropped {dropped} legacy retry entries"),
            );
        }
        Ok(Self {
            origins: file.origins,
            retry,
            rings: bounded_lists(file.rings),
            high_water: file.high_water,
            resume: file.resume,
        })
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        let file = DedupeFile {
            rings: plain_lists(&self.rings),
            high_water: self.high_water.clone(),
            resume: self.resume.clone(),
            origins: self.origins.clone(),
            retry: self.retry.clone(),
        };
        let json = serde_json::to_string_pretty(&file)
            .map_err(|err| format!("cannot serialize dedupe store: {err}"))?;
        crate::atomic_file::write_atomic(&state_dir.join("dedupe.json"), json.as_bytes())
    }

    pub fn seen(&self, room: &str, hash: &str) -> bool {
        self.rings
            .get(room)
            .is_some_and(|ring| ring.iter().any(|h| h == hash))
    }

    /// Record a hash. Returns true when the hash is new (not already in the
    /// room's ring).
    pub fn record(&mut self, room: &str, hash: &str) -> bool {
        push_bounded(self.rings.entry(room.to_string()).or_default(), hash)
    }

    pub fn ring_len(&self, room: &str) -> usize {
        self.rings.get(room).map_or(0, VecDeque::len)
    }

    /// True when the instant of `sent_at` is strictly
    /// below the room's high-water mark: the room has already been captured
    /// past that point, so an unseen hash this old is a re-read, not news.
    /// KakaoTalk's timestamps are minute-precision, so a message at exactly
    /// the mark can be a genuinely new message sharing the minute with the
    /// last one captured; only messages older than the mark are suppressed.
    pub fn below_high_water(&self, room: &str, sent_at: &str) -> bool {
        self.high_water
            .get(room)
            .is_some_and(|mark| state::time_order(sent_at, mark).is_lt())
    }

    /// Raise the room's high-water mark to `sent_at` when newer.
    pub fn observe_high_water(&mut self, room: &str, sent_at: &str) {
        let mark = self.high_water.entry(room.to_string()).or_default();
        if state::time_order(sent_at, mark).is_gt() {
            *mark = sent_at.to_string();
        }
    }
}

// ---------------------------------------------------------------------------
// Envelope file writing

/// Path: messages/<room-slug>/<YYYY-MM-DD>/<hhmmss>-<hash8>.json
pub fn envelope_path(sync_root: &Path, envelope: &kakao::Envelope) -> std::path::PathBuf {
    envelope_path_for_id(sync_root, envelope, &envelope.message.id)
}

fn envelope_path_for_id(
    sync_root: &Path,
    envelope: &kakao::Envelope,
    id: &str,
) -> std::path::PathBuf {
    let sent = &envelope.message.sent_at; // "YYYY-MM-DDTHH:MM:SS+09:00"
    let date = &sent[..10];
    let hhmmss: String = sent[11..19].chars().filter(|c| *c != ':').collect();
    sync_root
        .join("messages")
        .join(&envelope.message.room_slug)
        .join(date)
        .join(format!("{hhmmss}-{}.json", kakao::id_prefix(id)))
}

/// Use the same dated occurrence numbers as a normal cycle, including
/// preceding duplicates. Setup never expands previews or downloads files.
pub fn setup_sample(
    output: &kakao::ReadOutput,
    title: &str,
    slug: &str,
    limit: u32,
) -> Option<kakao::Envelope> {
    // Publishing a preview would make the first cycle skip its expansion.
    // Number the entire read before selecting the newest complete message.
    filing::filing_plan(
        &output.messages,
        limit as usize,
        title,
        slug,
        &state::now_local(),
        &output.engine,
        &mut DedupeStore::default(),
    )
    .into_iter()
    .zip(&output.messages)
    .rfind(|(_, raw)| raw.long_preview_row.is_none())
    .map(|(row, _)| row.envelope)
}

pub fn write_envelope(
    sync_root: &Path,
    envelope: &kakao::Envelope,
) -> Result<std::path::PathBuf, String> {
    let path = envelope_path(sync_root, envelope);
    let json = serde_json::to_string_pretty(envelope)
        .map_err(|err| format!("cannot serialize envelope: {err}"))?;
    crate::atomic_file::write_atomic(&path, json.as_bytes())?;
    Ok(path)
}

// ---------------------------------------------------------------------------
// One poll cycle (also the unit the end-to-end test drives)

#[derive(Default)]
pub struct CycleReport {
    /// Collection could not proceed safely. Leave the daily run retryable.
    pub collection_blocked: bool,
    /// A pause stopped the cycle before it had done all its work. Recorded
    /// where it stopped: the flag may be gone by the end of the cycle.
    pub paused: bool,
    /// Completed decisions without a read. Excluded from attempted room counts.
    pub skipped_unchanged: usize,
    pub rooms: Vec<RoomCycleCount>,
    pub new_messages: usize,
    pub files_captured: u32,
    pub files_failed: u32,
    /// Scrolls and presses refused because a dialog is open.
    pub files_dialog_refusals: u32,
    /// Wall time every room's file pass cost this cycle; 0 when `files.enabled` is false.
    pub files_pass_ms: u64,
    /// Failed rooms per cause.
    pub causes: std::collections::BTreeMap<kakao::BlockerCause, u32>,
    /// The first files pass that could save nothing, and why.
    pub files_deferred: Option<String>,
}

/// Run one poll cycle. Per-room errors are recorded and skipped, never
/// fatal. The pause flag is checked before and between rooms. The caller is
/// responsible for writing the heartbeat afterwards.
/// Set `AGENT_KAKAO_RELAY_NO_UI=1` to skip every System Events / driver call
/// in a cycle (the e2e tests set it so `cargo test` on the relay's own Mac
/// never drives the live KakaoTalk or races the daemon's automation lock).
fn ui_disabled() -> bool {
    std::env::var_os("AGENT_KAKAO_RELAY_NO_UI").is_some()
        || std::env::var_os("MARU_KAKAO_RELAY_NO_UI").is_some()
}

/// Retries a failing `guard` up to `GUARD_ATTEMPTS` times, `retry_delay`
/// apart, before giving up. KakaoTalk's accessibility server stalls
/// transiently now and then; this keeps one stall from blocking a whole
/// cycle. The final attempt's `Err` is returned unchanged so the
/// "collection blocked" path and its message stay exactly as before.
/// `quiet` drops the per-attempt lines while a block is already logged.
/// `close_strays` goes to the guard: false while a Save confirmation is
/// awaiting, so its stray-window close leaves every window open.
fn guard_with_retry(
    guard: &mut impl FnMut(bool) -> Result<bool, String>,
    close_strays: bool,
    retry_delay: Duration,
    state_dir: &Path,
    quiet: bool,
) -> Result<bool, String> {
    let mut attempt = 1;
    loop {
        match guard(close_strays) {
            Ok(v) => return Ok(v),
            Err(err) if crate::kakao_window::tab_refused(&err) => return Err(err),
            Err(err) if attempt < GUARD_ATTEMPTS => {
                if !quiet {
                    state::log_line(
                        state_dir,
                        &format!(
                            "chats-tab guard failed (attempt {attempt}/{GUARD_ATTEMPTS}): {err}; retrying in {}s",
                            retry_delay.as_secs()
                        ),
                    );
                }
                std::thread::sleep(retry_delay);
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Sleep `delay` in steps of at most a second; false as soon as `paused`.
fn wait_unless_paused(delay: Duration, paused: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + delay;
    loop {
        if paused() {
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_secs(1)));
    }
}

/// Resolve UI-requested room names to managed chats in poll order. An empty
/// `names` selects every managed room. Only managed rooms are selectable: an
/// unknown or disabled name is an error, not a silent skip.
pub fn select_rooms<'a>(
    config: &'a Config,
    names: &[String],
) -> Result<Vec<&'a ChatConfig>, String> {
    let managed = config.managed_chats();
    if names.is_empty() {
        return Ok(managed);
    }
    for name in names {
        let name = name.trim();
        if !managed.iter().any(|chat| chat.name == name) {
            return Err(format!("room {name:?} is not a managed room"));
        }
    }
    let requested: std::collections::HashSet<&str> = names.iter().map(|name| name.trim()).collect();
    // Filtering `managed` (not `names`) is what gives priority order and
    // dedupe for free.
    Ok(managed
        .into_iter()
        .filter(|chat| requested.contains(chat.name.as_str()))
        .collect())
}

fn state_blocked(state_dir: &Path, runtime: &mut RuntimeInfo, reason: &str) -> CycleReport {
    runtime.cycle_in_progress = false;
    runtime.last_cycle_finished = Some(runtime.now_string());
    // A state failure ends this attempt, without changing an existing
    // driver or config block that also controls the send queue.
    if runtime.cycle_kind == Some("manual") || runtime.collection_error.as_deref() != Some(reason) {
        state::log_line(state_dir, &format!("collection blocked: {reason}"));
        runtime.push_error(reason.to_owned());
        runtime.collection_error = Some(reason.to_owned());
    }
    CycleReport {
        collection_blocked: true,
        ..CycleReport::default()
    }
}

pub fn poll_once(
    config: &Config,
    client: &KakaoClient,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
) -> CycleReport {
    let _collector = match state::collection_lock(state_dir) {
        Ok(lock) => lock,
        Err(reason) => return state_blocked(state_dir, runtime, &reason),
    };
    poll_rooms(
        config,
        &config.managed_chats(),
        client,
        state_dir,
        runtime,
        true,
        &mut |_| {},
    )
}

/// One cycle over `rooms` with the real chats-tab guard.
fn poll_rooms(
    config: &Config,
    rooms: &[&ChatConfig],
    client: &KakaoClient,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
    honor_pause: bool,
    on_room: &mut dyn FnMut(&RoomCycleCount),
) -> CycleReport {
    let mut guard = crate::kakao_window::chats_tab_guard(client, &crate::kakao_window::OsaScript);
    poll_once_with_guard(
        config,
        rooms,
        client,
        state_dir,
        runtime,
        GUARD_RETRY_DELAY,
        &FOCUS_RETRY_DELAYS,
        |close_strays| {
            if ui_disabled() {
                Ok(false)
            } else {
                guard(close_strays)
            }
        },
        honor_pause,
        on_room,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn poll_once_with_guard(
    config: &Config,
    rooms: &[&ChatConfig],
    client: &KakaoClient,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
    guard_retry_delay: Duration,
    focus_retry_delays: &[Duration],
    mut guard: impl FnMut(bool) -> Result<bool, String>,
    honor_pause: bool,
    on_room: &mut dyn FnMut(&RoomCycleCount),
    // Tests stand in their own file UI; a real cycle resolves the driver.
    file_ui: Option<Box<dyn RoomFileUi>>,
) -> CycleReport {
    let sync_root = config.sync_root();
    let started = config.now();
    runtime.schedule_timezone = started.time_zone().iana_name().map(str::to_owned);
    runtime.last_cycle_started = Some(state::fmt_time(&started));
    runtime.room_counts = Vec::new();
    runtime.files_captured_last_cycle = 0;
    runtime.files_pass_ms_last_cycle = 0;
    runtime.open_scan_ms_last_cycle = 0;
    runtime.stale_retries_last_cycle = 0;
    runtime.read_wait_ms_last_cycle = 0;
    runtime.read_not_ready_last_cycle = 0;
    runtime.files_dialog_refusals_last_cycle = 0;
    runtime.files_confirmed_last_cycle = 0;
    runtime.truncated_last_cycle = 0;
    runtime.sync_root_writable = Some(state::sync_root_writable(&sync_root));

    let mut report = CycleReport::default();
    let scheduled = runtime.cycle_kind != Some("manual");
    // Consume proof before probing. A crash, blocked cycle or pause cannot
    // leave a previously qualified series in place for a later attempt.
    let mut observations = if scheduled {
        SkipHistory::begin(config, state_dir)
    } else {
        None
    };
    if rooms.is_empty() {
        runtime.kakao_ready = None;
        runtime.collection_error = None;
        runtime.kakao_detail = Some("No managed rooms; KakaoTalk was not checked".into());
        runtime.last_cycle_finished = Some(runtime.now_string());
        note_unblocked(state_dir, runtime);
        return report;
    }

    // Stop before probing the driver or refreshing any room data if the
    // previous marks cannot be read.
    let mut dedupe = match DedupeStore::load(state_dir) {
        Ok(store) => store,
        Err(reason) => return state_blocked(state_dir, runtime, &reason),
    };
    runtime.collection_error = None;
    let files_enabled = config.files.enabled && rooms.iter().any(|c| c.enabled && c.files_allowed);
    let mut files_requested =
        files_enabled && config.files_download_dir().is_some() && !ui_disabled();

    // Do not touch the chat UI while the folder assignments are unknown.
    let published = match crate::rooms::read_rooms_file(&sync_root) {
        Ok(file) => file,
        Err(error) => {
            registry_blocked(&mut report, runtime, state_dir, error);
            return report;
        }
    };

    let mut files_on = files_requested;
    // Whether the close path can close a room window: only the driver
    // backend (or a test's file UI) can.
    let mut can_close = true;
    if files_enabled && config.files_download_dir().is_none() {
        state::log_line(
            state_dir,
            "files: enabled but files.download_dir is not set; skipping",
        );
    }
    // Integration tests link the normal library. In a no-UI cycle, skip
    // driver discovery itself as well as the UI calls.
    let backend = || {
        if ui_disabled() {
            files::FileUiBackend::Disabled("UI disabled".into())
        } else {
            files::resolve_ax_helper(&config.files)
        }
    };
    let file_ui: Box<dyn RoomFileUi> = file_ui.unwrap_or_else(|| match backend() {
        files::FileUiBackend::AxHelper(binary) => Box::new(files::AxHelperUi {
            binary,
            snapshot_dir: Some(state_dir.join("snapshots")),
            accept_nonfriend_warning: config.files.accept_nonfriend_warning,
        }),
        files::FileUiBackend::Disabled(reason) => {
            if files_on {
                files::log_disabled_backend_once(state_dir, &reason);
            }
            files_on = false;
            can_close = false;
            Box::new(files::SystemEventsUi {
                runner: &crate::kakao_window::OsaScript,
            })
        }
    });

    // An expansion needs the window its read kept open, and only the
    // close path closes that window, so it needs a backend that can close.
    let expand_on = config.collect.expand_long && can_close && !ui_disabled();

    // Check file storage before the first driver call. A file outage
    // defers just the file pass. Pending confirmations protect windows
    // from the chats-tab guard even when capture is disabled.
    let mut file_ring = files::FileRing::load(state_dir);
    file_ring.timezone = Some(started.time_zone().clone());
    let unavailable = file_ring.read_error.clone().or_else(|| {
        config
            .files_download_dir()
            .filter(|_| files_requested)
            .and_then(|dir| files::dir_snapshot(&dir).err())
    });
    if unavailable != runtime.files_preflight_logged {
        if let Some(reason) = &unavailable {
            let error = format!("files: no file saved: {reason}");
            state::log_line(state_dir, &error);
            runtime.push_error(error);
        }
        runtime.files_preflight_logged.clone_from(&unavailable);
    }
    if unavailable.is_some() {
        report.files_deferred = unavailable;
        files_on = false;
        files_requested = false;
    }
    // A previous photo press can own the screen even if downloads
    // have since been switched off. Check before any driver input.
    if let Err(error) = files::photos::recover(config, state_dir, &mut file_ring) {
        photo_blocked(&mut report, runtime, state_dir, error);
        return report;
    }

    // Even status may launch the app. Check pending exports first.
    if let Err(reason) = crate::native::check_export_ui(client.driver(), state_dir) {
        driver_blocked(&mut report, runtime, state_dir, reason);
        return report;
    }

    // The driver's `status`: `kakao.ready`, and whether the cycle may
    // run at all. It launches KakaoTalk when it is not running, and it
    // also blocks on a missing or ungranted driver.
    let probe = kakao::kakao_probe(Some(kakao::driver_status(
        client.driver(),
        &state_dir.join("snapshots"),
    )));
    runtime.kakao_driver = Some(client.driver().display().to_string());
    runtime.kakao_ready = probe.ready;
    runtime.kakao_detail = Some(probe.detail);

    if let Some(reason) = probe.block {
        driver_blocked(&mut report, runtime, state_dir, reason);
        return report;
    }
    // An unavailable main window is a blocked collection, not 49 unrelated
    // room failures. Do not consume the daily run while recovery is needed.
    let quiet = runtime.block_logged.is_some();
    let close_strays = !file_ring.has_awaiting();
    match guard_with_retry(
        &mut guard,
        close_strays,
        guard_retry_delay,
        state_dir,
        quiet,
    ) {
        Ok(true) => state::log_line(state_dir, "chats-tab guard: switched KakaoTalk to Chats"),
        Ok(false) => {}
        Err(err) => {
            driver_blocked(&mut report, runtime, state_dir, err);
            return report;
        }
    }
    // `status` and the start guard passed: any logged block is over, so a
    // block later in this cycle is logged again.
    note_unblocked(state_dir, runtime);

    if honor_pause && state::is_paused(state_dir) {
        report.paused = true;
        runtime.last_cycle_finished = Some(runtime.now_string());
        note_unblocked(state_dir, runtime);
        return report;
    }
    let (ambiguous, scan) = ambiguity_marks(config, client, state_dir, published.as_ref());
    // Recheck after the UI wait. Use the same snapshot for both activity
    // and filing, and do not derive fresh assignments if it disappeared.
    let latest = match crate::rooms::read_rooms_file(&sync_root) {
        Ok(None) if published.is_some() => {
            registry_blocked(&mut report, runtime, state_dir, "Cannot load rooms/rooms.json after scanning. Restore the registry before retrying.".into());
            return report;
        }
        Ok(file) => file,
        Err(error) => {
            registry_blocked(&mut report, runtime, state_dir, error);
            return report;
        }
    };
    let slug_map = assigned_slugs(config, latest.as_ref());
    if let (Some(scan), Some(file)) = (&scan, latest) {
        if let Err(err) = crate::rooms::refresh_activity(&sync_root, config, scan, file) {
            state::log_line(state_dir, &format!("cannot refresh room activity: {err}"));
        }
    }

    let mut rooms_failing = RoomsFailing::load(state_dir);
    // Daily mode retries a blocked run the same day: one cycle per local date.
    // Otherwise each call is its own cycle.
    let cycle_id = if config.schedule.is_some() {
        started.date().to_string()
    } else {
        jiff::Timestamp::now().as_nanosecond().to_string()
    };
    // A room that is no longer managed would otherwise alert forever.
    let managed_slugs: std::collections::HashSet<&String> = config
        .managed_chats()
        .iter()
        .filter_map(|chat| slug_map.get(&chat.name))
        .collect();
    let tracked = rooms_failing.rooms.len() + rooms_failing.resolved.len();
    rooms_failing
        .rooms
        .retain(|slug, _| managed_slugs.contains(slug));
    rooms_failing
        .resolved
        .retain(|slug, _| managed_slugs.contains(slug));
    // Saved now: a cycle that blocks before any room records would otherwise
    // keep publishing the pruned room.
    if rooms_failing.rooms.len() + rooms_failing.resolved.len() < tracked {
        if let Err(err) = rooms_failing.save(state_dir) {
            state::log_line(
                state_dir,
                &format!("cannot persist room failure counts: {err}"),
            );
        }
    }
    // Wall-clock ceiling for one room's file pass; 0 disables it.
    let room_budget = (config.files.room_time_budget_secs > 0)
        .then(|| std::time::Duration::from_secs(config.files.room_time_budget_secs));
    let today = config.now().date();

    // Presses from earlier cycles whose downloads have landed since: promote
    // them before any room is opened, so a file queued behind a big one gets
    // its manifest line even if its room is quiet now.
    if let Some(download_dir) = config.files_download_dir().filter(|_| files_requested) {
        let reconciled = files::reconcile_pending_with_folders(
            &mut file_ring,
            &download_dir,
            &sync_root,
            today,
            config.files.room_folders,
            |name| {
                config
                    .chat(name)
                    .is_some_and(|c| c.enabled && c.files_allowed)
            },
        );
        report.files_captured += reconciled.promoted;
        if reconciled.promoted + reconciled.expired + reconciled.declined + reconciled.still_pending
            > 0
        {
            state::log_line(
                state_dir,
                &format!(
                    "files: reconcile promoted {}, dropped {}, declined {}, still pending {}",
                    reconciled.promoted,
                    reconciled.expired,
                    reconciled.declined,
                    reconciled.still_pending
                ),
            );
        }
        for err in &reconciled.errors {
            state::log_line(state_dir, &format!("files: {err}"));
        }
        // Persist ring immediately after reconcile: manifest lines are durable
        // the moment they are appended; ring must not lag behind them across
        // a restart. Same pattern after each room's capture_room below.
        if let Err(err) = file_ring.save(state_dir) {
            state::log_line(
                state_dir,
                &format!("cannot persist file ring after reconcile: {err}"),
            );
        }
        runtime.files_awaiting_confirmation = file_ring.awaiting_confirmation();
    }

    let slug_of = |chat: &ChatConfig| {
        slug_map.get(&chat.name).cloned().unwrap_or_else(|| {
            crate::rooms::slug_for(&chat.name, &std::collections::HashSet::new())
        })
    };
    // Keep the original shadow decision even for file and photo rooms.
    // Their content can change without a newer chat-list row.
    let mut last_read = state::LastRead::load(state_dir);
    let decision_day = read_date(started.date());
    let night = scheduled.then(|| decision_day.to_string());
    let skips: Vec<bool> = rooms
        .iter()
        .map(|chat| {
            scan.as_ref().is_some_and(|scan| {
                let slug = slug_of(chat);
                would_skip(
                    row_date(scan, &ambiguous, chat),
                    last_read.date_of(&slug, &chat.name),
                    !file_ring.room_settled(&chat.name),
                    rooms_failing.rooms.contains_key(&slug),
                    scheduled,
                    decision_day,
                )
            })
        })
        .collect();
    state::log_line(
        state_dir,
        &format!(
            "skip-unchanged shadow: cycle start: would skip {} of {} rooms{}",
            skips.iter().filter(|skip| **skip).count(),
            rooms.len(),
            if scan.is_some() {
                ""
            } else {
                " (the cycle chats pass failed, so no room qualifies)"
            }
        ),
    );
    // Would-skip rooms that had a new message or file this cycle.
    let mut skipped_news: Vec<String> = Vec::new();
    let mut complete = scan.is_some() && runtime.sync_root_writable == Some(true);
    let mut exports_paused = false;

    for (chat, &would_skip) in rooms.iter().zip(&skips) {
        // Pause can be toggled between rooms; honor it quickly.
        if honor_pause && state::is_paused(state_dir) {
            state::log_line(state_dir, "paused mid-cycle; stopping room reads");
            report.paused = true;
            break;
        }
        let slug = slug_of(chat);
        // A hold or a recent export affects only this room's optional export.
        // Keep the ordinary read, file pass and send queue independent.
        let export = if config.export.allows(chat) && !ui_disabled() {
            let state = crate::native::ExportState::new(state_dir, &slug);
            match state.due(config.now().timestamp()) {
                Ok(true) => Some(state),
                Ok(false) => None,
                Err(reason) => {
                    let error = format!("export {}: {reason}", chat.name);
                    state::log_line(state_dir, &error);
                    runtime.push_error(error);
                    None
                }
            }
        } else {
            None
        };
        if let Some(history) = &mut observations {
            // A photo setting keeps the room in the read pass even if the
            // separate file grant still prevents a download.
            let media_room =
                chat.files_allowed || (config.files.photos_enabled && chat.photos_allowed);
            let eligible = would_skip
                && !media_room
                && !dedupe.resume.contains_key(&chat.name)
                && dedupe.ring_len(&chat.name) > 0;
            // A due export forces a read like a regular sweep. It neither
            // earns evidence nor breaks an otherwise eligible series.
            if eligible && export.is_none() {
                let last = last_read.date_of(&slug, &chat.name);
                if history.can_skip(&slug, last, decision_day) {
                    report.skipped_unchanged += 1;
                    continue;
                }
                history.observe(&slug);
            } else if !eligible && !full_sweep_day(decision_day) {
                history.clean.remove(&slug);
            }
        }
        // A due export still requires its read, even when this cycle's
        // remaining menu presses have been deferred.
        let export = export.filter(|_| !exports_paused);
        let mut count = RoomCycleCount {
            chat: chat.name.clone(),
            slug: slug.clone(),
            read: 0,
            new: 0,
            error: None,
            files: 0,
            files_failed: 0,
            files_pass_ms: 0,
            files_scroll_failed: 0,
            engine: String::new(),
            native_failures: 0,
            open_scan_ms: 0,
            stale_retries: 0,
            read_wait_ms: 0,
            read_not_ready: 0,
            files_awaiting: 0,
            files_confirmed: 0,
            would_skip,
            truncated: false,
        };
        // A title several chat rooms share is never read, by
        // any engine or fallback; it counts as a failed cycle for the room.
        if ambiguous.contains(&crate::rooms::nfc(&chat.name)) {
            let msg = format!(
                "skipped {}: several chat rooms share this title (ambiguous); not read",
                chat.name
            );
            state::log_line(state_dir, &msg);
            runtime.push_error(msg.clone());
            count.error = Some(msg.clone());
            let skip = Err((kakao::BlockerCause::SharedTitleAtCycleStart, msg));
            *report
                .causes
                .entry(kakao::BlockerCause::SharedTitleAtCycleStart)
                .or_default() += 1;
            record_failing(
                &mut rooms_failing,
                &slug,
                skip,
                &cycle_id,
                night.as_deref(),
                state_dir,
                &config.now(),
            );
            on_room(&count);
            report.rooms.push(count);
            continue;
        }
        // Windows this room may leave open, closed in one place after the
        // match below whatever the outcome was: a `--keep-window` read
        // leaves one behind on success, on a room-title mismatch and on a
        // read error alike, and an open window is what corrupts later scans.
        let room_files = chat.enabled && chat.files_allowed;
        let photos_allowed = config.files.allows_photos(chat);
        let windows_kept = (files_on && room_files) || expand_on || (export.is_some() && can_close);
        let mut open_windows = windows_to_close(windows_kept, &chat.name, None);
        // Recheck between rooms: a previous read or a user action may have
        // closed the main window. Never continue with an unusable UI.
        let quiet = runtime.block_logged.is_some();
        let close_strays = !file_ring.has_awaiting();
        if let Err(err) = guard_with_retry(
            &mut guard,
            close_strays,
            guard_retry_delay,
            state_dir,
            quiet,
        ) {
            driver_blocked(&mut report, runtime, state_dir, err);
            break;
        }
        // A protected Save owner must stay open even if its file backend is disabled.
        let keep_window = windows_kept
            || file_ring.read_error.is_some()
            || !file_ring.awaiting_in(&chat.name).is_empty();
        let mut structure = serde_json::Value::Null;
        let mut read_room = |day| {
            client.read_native_with_structure(
                &chat.name,
                config.read_limit,
                keep_window,
                chat.kind,
                would_skip.then_some(&mut structure),
                day,
                files_on && photos_allowed,
            )
        };
        // The day the transcript is read, taken before the read so it
        // is never later than the read itself (a read at 23:59 whose files
        // pass ends after midnight is dated the earlier day).
        let read_day = read_date(config.now().date());
        let mut read = read_room(read_day);
        // `[NOT_FRONTMOST]` came before any list pass and any input, so
        // it says nothing about the room: re-read it after each wait, then
        // block the cycle as a failed guard does. The room
        // is neither counted nor recorded in `rooms-failing` for it.
        let mut paused = false;
        for (attempt, delay) in focus_retry_delays.iter().enumerate() {
            let Err(err @ kakao::KakaoError::NotFrontmost(_)) = &read else {
                break;
            };
            state::log_line(
                state_dir,
                &format!(
                    "native open {}: {err} (attempt {}/{}); retrying in {}s",
                    chat.name,
                    attempt + 1,
                    focus_retry_delays.len() + 1,
                    delay.as_secs()
                ),
            );
            if !wait_unless_paused(*delay, || honor_pause && state::is_paused(state_dir)) {
                paused = true;
                break;
            }
            read = read_room(read_day);
        }
        // Messages can arrive during the read or a focus retry. Estimate
        // their dates from the final read, before any later room work.
        let reference = message_reference(config);
        if paused {
            state::log_line(state_dir, "paused mid-cycle; stopping room reads");
            report.paused = true;
            break;
        }
        if let Err(err @ kakao::KakaoError::NotFrontmost(_)) = &read {
            let waited: u64 = focus_retry_delays.iter().map(Duration::as_secs).sum();
            // The driver's message carries the step; this adds the room,
            // the retries and that the backoff retries the cycle.
            let reason = format!(
                "{err} (on {}, still after {} retries over {waited}s; the cycle retries by itself)",
                chat.name,
                focus_retry_delays.len(),
            );
            driver_blocked(&mut report, runtime, state_dir, reason);
            break;
        }
        count.native_failures = u32::from(read.is_err());
        // Why the room failed this cycle, for its blocker.
        let mut blocker = None;
        let mut storage_retry_deferred = false;
        // An expansion that may have left its dialog open: no more
        // expansions and no files pass in this room, and the cycle blocks.
        let mut dialog_left_open: Option<String> = None;
        // Every open's scan counts, a failed read's too; a stale retry
        // counts only when the read recovered, a read still stale is a
        // native failure above.
        count.open_scan_ms = client.read_scan_ms();
        count.stale_retries =
            u32::from(matches!(&read, Ok(output) if output.stale_retry.is_some()));
        // Each dump's wait for the rendered transcript, a failed read's too;
        // one numbers-only line for a dump the driver slept for (it
        // dumped more than once).
        for wait in client.read_waits() {
            count.read_wait_ms += wait.wait_ms;
            count.read_not_ready += u32::from(wait.ready == Some(false));
            if wait.polls > 1 {
                state::log_line(
                    state_dir,
                    &format!("native read {}: {}", chat.name, wait.note()),
                );
            }
        }
        // Whether the dump the read used was rendered; a driver that
        // does not wait reports none, which the relay's own check covers.
        let final_dump_ready = client
            .read_waits()
            .last()
            .is_none_or(|wait| wait.ready != Some(false));
        // A stale retry's dumps, as structure only, for diagnosing what got
        // past the driver's wait; never fails the read.
        let stale_dumps = client.take_stale_dumps();
        if !stale_dumps.is_empty() {
            if let Err(err) = save_stale_dumps(state_dir, &slug, &stale_dumps) {
                state::log_line(
                    state_dir,
                    &format!("cannot save the stale dump copy for {}: {err}", chat.name),
                );
            }
        }
        match read {
            Ok(output) if crate::rooms::nfc(&output.chat) != crate::rooms::nfc(&chat.name) => {
                // KakaoTalk's search matches participants as well as titles, so a
                // room that was unambiguous when added can resolve to a different
                // room once a same-named group appears. Never file a room's
                // messages under the wrong room.
                let msg = format!(
                    "the driver opened {:?} instead of {:?}; skipped",
                    output.chat, chat.name
                );
                state::log_line(state_dir, &msg);
                runtime.push_error(msg.clone());
                count.error = Some(msg.clone());
                blocker = Some((kakao::BlockerCause::ReadFailed, msg));
                // With --keep-window the window left open is titled
                // output.chat, not chat.name; close both.
                open_windows = windows_to_close(windows_kept, &chat.name, Some(&output.chat));
            }
            Ok(output) => {
                count.engine = output.engine.clone();
                state::log_line(
                    state_dir,
                    &format!("native read: notices_omitted={}", output.skipped_notices),
                );
                // The stale-dump guard retried this read: the
                // read recovered, so log it and keep counting the room.
                if let Some(reason) = &output.stale_retry {
                    state::log_line(state_dir, &format!("native read {}: {reason}", chat.name));
                }
                if output.open_unreadable_rows > 0 {
                    state::log_line(
                        state_dir,
                        &format!(
                            "native open {}: {} chat-list rows needed a second read",
                            chat.name, output.open_unreadable_rows
                        ),
                    );
                }
                if output.open_rescans > 0 {
                    state::log_line(
                        state_dir,
                        &format!("native open {}: rescans {}", chat.name, output.open_rescans),
                    );
                }
                // A strategy line for each successful read, `existing` too: its
                // scan costs the same.
                if let Some(strategy) = output.open_strategy.as_deref() {
                    // The pass time rides along, so its drift shows nightly,
                    // each pass's and the list size too.
                    let scan = output
                        .open_scan_ms
                        .map(|ms| format!(", scan {ms} ms"))
                        .unwrap_or_default();
                    let passes = if output.open_passes_ms.is_empty() {
                        String::new()
                    } else {
                        let each: Vec<String> =
                            output.open_passes_ms.iter().map(u64::to_string).collect();
                        format!(
                            " (passes {} ms, {} rows)",
                            each.join("+"),
                            output.open_list_rows
                        )
                    };
                    // A slow activation only.
                    let activation = output
                        .open_activation_ms
                        .filter(|ms| *ms >= 1000)
                        .map(|ms| format!(", activation {ms} ms"))
                        .unwrap_or_default();
                    state::log_line(
                        state_dir,
                        &format!(
                            "native open {}: strategy {strategy}{scan}{passes}{activation}",
                            chat.name
                        ),
                    );
                }
                let transcript_read = !output.messages.is_empty() && final_dump_ready;
                // An incomplete transcript cannot confirm recovery, even
                // for an estimated timestamp with no dated resume point.
                storage_retry_deferred = !transcript_read
                    && rooms_failing
                        .rooms
                        .get(&slug)
                        .and_then(|room| room.blocker.as_ref())
                        .is_some_and(|b| b.cause == kakao::BlockerCause::MessageStorageFailed);
                // A partial first batch may have advanced high_water. Its
                // resume point keeps the original empty mark until retry.
                let first_collection = !dedupe.high_water.contains_key(&chat.name)
                    || dedupe
                        .resume
                        .get(&chat.name)
                        .is_some_and(|point| point.mark.is_empty());
                // A partial dump can omit the failed row. Filing a later row
                // would anchor the next read past it, even if we kept the point.
                // Keep a pending resume out of the planner until the next
                // complete transcript. Every visible row still participates
                // in file matching, even when no new writes are allowed.
                let deferred = if transcript_read {
                    None
                } else {
                    dedupe.resume.remove(&chat.name)
                };
                count.read = output.messages.len();
                if let Some(line) = crate::native::missing_time_summary(&output.messages) {
                    state::log_line(state_dir, &line);
                }
                let plan = filing::filing_plan(
                    &output.messages,
                    config.read_limit as usize,
                    &chat.name,
                    &slug,
                    &reference,
                    &output.engine,
                    &mut dedupe,
                );
                // Update the mark only after deciding the entire batch.
                let mut newest_sent_at: Option<String> = None;
                let mut file_messages = files::MessageIndex::default();
                // Every new envelope written, and
                // this room's files pass, when one ran.
                let mut envelopes_written = deferred.is_none();
                if let Some(point) = deferred {
                    dedupe.resume.insert(chat.name.clone(), point);
                }
                let mut files_collected: Option<bool> = None;
                let mut files_news = 0;
                let mut photo_started = None;
                let mut photo_presses = 0;
                let mut outside_first_day = 0u32;
                let mut photo_skips = std::collections::BTreeMap::<String, u32>::new();
                let corrections = filing::time_records(&sync_root, &slug);
                let mut matched = HashMap::new();
                let estimates = filing::published_without_clock(
                    &sync_root,
                    &slug,
                    &plan,
                    &dedupe,
                    reference.time_zone(),
                    &corrections,
                )
                .and_then(|found| {
                    matched = found;
                    filing::published_estimates(&sync_root, &slug, &plan, &dedupe, &matched)
                });
                let times = filing::published_times(&sync_root, &slug, &plan, corrections);
                for (i, (raw, mut row)) in output.messages.iter().zip(plan).enumerate() {
                    // This read can link to the stored occurrence. Even
                    // should_write can remember an undated key, so bypass it.
                    if let Some(saved) = matched.get(&i) {
                        file_messages.add_message(
                            &raw.attachment_names,
                            &saved.id,
                            &saved.sent_at[11..16],
                            true,
                        );
                        continue;
                    }
                    // Stop new writes after a failure, but keep checking earlier
                    // captures for the file pass, which still runs.
                    let skipped = !envelopes_written || !row.should_write(&mut dedupe, &chat.name);
                    // The envelope may have reached the bus before a failed
                    // dedupe save. Restore its keys without expanding it again
                    // or advancing the mark to a later estimated date.
                    let published = if skipped {
                        Ok(None)
                    } else if row.envelope.message.sent_at_estimated {
                        row.published_at(&sync_root, &estimates)
                    } else {
                        row.published_at(&sync_root, &times)
                    };
                    let envelope = &mut row.envelope;
                    // A long message about to be filed gets its whole
                    // text; the id stays the preview's. A failed or refused
                    // expansion files the preview, marked, and is not tried
                    // again: its id is filed.
                    if let Some(row) = raw
                        .long_preview_row
                        .filter(|_| expand_on && !skipped && matches!(published, Ok(None)))
                    {
                        let expanded = if dialog_left_open.is_some() {
                            Err("not tried: an earlier expansion in this room may have left its dialog open".to_string())
                        } else if let Some(rows) = output.rows_sha256.as_deref() {
                            client
                                .expand(&chat.name, row, config.read_limit, rows, &raw.body)
                                .map_err(|err| {
                                    if matches!(err, kakao::KakaoError::DialogLeftOpen(_)) {
                                        dialog_left_open = Some(err.to_string());
                                    }
                                    err.to_string()
                                })
                        } else {
                            // Nothing pressed: the read cannot pin its rows.
                            Err(
                                "not tried: the read carried no rows_sha256; update the driver"
                                    .to_string(),
                            )
                        };
                        let line = match expanded {
                            Ok((text, dialog_ms)) => {
                                let line = format!(
                                    "whole text read ({} characters, dialog {dialog_ms} ms)",
                                    text.chars().count()
                                );
                                envelope.message.text = text;
                                line
                            }
                            Err(reason) => {
                                envelope.message.text_truncated = true;
                                format!("{reason}; filing the 500-character preview with text_truncated")
                            }
                        };
                        state::log_line(
                            state_dir,
                            &format!("expand {}: row {row}: {line}", chat.name),
                        );
                    }
                    // Whether this message's envelope is on the bus, the only
                    // messages a file may link to: a skipped one counts
                    // when an earlier cycle filed it (a file is often saved a
                    // cycle after its message), a failed write never does.
                    // Unfiled file messages are still indexed, so they can
                    // make a tie but never be the link target.
                    let filed = if skipped {
                        !raw.attachment_names.is_empty() && row.find_existing(&sync_root)
                    } else {
                        let result = match published {
                            Ok(Some(sent)) => Ok((sent, false)),
                            Ok(None) => write_envelope(&sync_root, envelope)
                                .map(|_| (envelope.message.sent_at.clone(), true)),
                            Err(err) => Err(format!("cannot verify existing message: {err}")),
                        };
                        match result {
                            Ok((sent, new)) => {
                                if new {
                                    count.truncated |= i == 0
                                        && !envelope.message.sent_at_estimated
                                        && dedupe.high_water.get(&chat.name).is_some_and(|mark| {
                                            state::time_order(&sent, mark).is_gt()
                                        });
                                    count.new += 1;
                                    report.new_messages += 1;
                                    // A new envelope supplies the actual occurrence ID.
                                    // Never reconstruct a photo link from time or filename.
                                    let single_photo = photos_allowed
                                        && raw.is_photo_only()
                                        && raw.image_count == 1;
                                    if single_photo
                                        && first_collection
                                        && raw
                                            .date
                                            .as_deref()
                                            .is_some_and(|date| date != read_day.to_string())
                                    {
                                        outside_first_day += 1;
                                    } else if single_photo {
                                        use files::photos::{CaptureError::*, PhotoWait};
                                        let result = if report.files_deferred.is_some() {
                                            Err(Skipped("file capture deferred".into()))
                                        } else if !files_on {
                                            Err(Skipped("file capture unavailable".into()))
                                        } else if !transcript_read {
                                            Err(Skipped("transcript not ready".into()))
                                        } else if i < count
                                            .read
                                            .saturating_sub(config.read_limit as usize)
                                        {
                                            Err(Skipped("outside read_limit window".into()))
                                        } else if dialog_left_open.is_some() {
                                            Err(Skipped("unresolved input".into()))
                                        } else if photo_presses >= config.files.per_cycle_limit {
                                            Err(Skipped("files.per_cycle_limit reached".into()))
                                        } else if honor_pause && state::is_paused(state_dir) {
                                            Err(Skipped("collection paused".into()))
                                        } else {
                                            let started = *photo_started
                                                .get_or_insert_with(std::time::Instant::now);
                                            let deadline = room_budget
                                                .and_then(|budget| started.checked_add(budget));
                                            files::photos::capture(
                                                config,
                                                state_dir,
                                                client.driver(),
                                                &mut file_ring,
                                                raw,
                                                &envelope.message,
                                                output.photo_sha256.as_deref(),
                                                PhotoWait::new(deadline),
                                            )
                                        };
                                        if matches!(result, Ok(true) | Err(Rejected(_))) {
                                            photo_presses += 1;
                                        }
                                        match result {
                                            Ok(true) => {
                                                count.files += 1;
                                                report.files_captured += 1;
                                            }
                                            Ok(false) => {}
                                            Err(Skipped(reason) | Rejected(reason)) => {
                                                *photo_skips.entry(reason).or_default() += 1;
                                            }
                                            Err(Uncertain(reason)) => {
                                                count.files_failed += 1;
                                                report.files_failed += 1;
                                                dialog_left_open =
                                                    Some(format!("photo download: {reason}"));
                                            }
                                        }
                                    }
                                }
                                row.record(&mut dedupe, &chat.name);
                                if newest_sent_at
                                    .as_ref()
                                    .is_none_or(|current| state::time_order(&sent, current).is_gt())
                                {
                                    newest_sent_at = Some(sent);
                                }
                                true
                            }
                            Err(err) => {
                                // Set the failure here. A deferred transcript also leaves
                                // envelopes_written false but has no storage error.
                                let cause = kakao::BlockerCause::MessageStorageFailed;
                                let detail = format!("{err}. {}", cause.step());
                                let msg =
                                    format!("cannot write envelope for {}: {detail}", chat.name);
                                state::log_line(state_dir, &msg);
                                runtime.push_error(msg);
                                count.error = Some(detail);
                                blocker = Some((cause, err));
                                row.failed(&mut dedupe, &chat.name);
                                envelopes_written = false;
                                false
                            }
                        }
                    };
                    file_messages.add_message(
                        &raw.attachment_names,
                        &row.envelope.message.id,
                        &raw.time_raw,
                        filed,
                    );
                }
                let skip_note = |skipped: u32, reason: &str| {
                    let unit = if skipped == 1 { "photo" } else { "photos" };
                    format!("{slug}: {skipped} {unit} skipped ({reason}). No automatic retry.")
                };
                if outside_first_day > 0 {
                    state::log_line(
                        state_dir,
                        &skip_note(outside_first_day, "outside first collection day"),
                    );
                }
                for (reason, skipped) in photo_skips {
                    count.files_failed += skipped;
                    report.files_failed += skipped;
                    let note = skip_note(skipped, &reason);
                    state::log_line(state_dir, &note);
                    runtime.push_error(note);
                }
                if let Some(sent_at) = newest_sent_at {
                    dedupe.observe_high_water(&chat.name, &sent_at);
                }
                if let Some(reason) = &dialog_left_open {
                    if let Some(started) = photo_started {
                        count.files_pass_ms = started.elapsed().as_millis() as u64;
                    }
                    state::log_line(
                        state_dir,
                        &format!(
                            "files {}: pass skipped and room windows left open: {reason}",
                            chat.name
                        ),
                    );
                    open_windows.clear();
                } else if files_on && room_files {
                    let pass_started = photo_started.unwrap_or_else(std::time::Instant::now);
                    let mut remaining = config.files.clone();
                    remaining.per_cycle_limit =
                        remaining.per_cycle_limit.saturating_sub(photo_presses);
                    let pending = if transcript_read && envelopes_written {
                        files::outstanding::prepare(
                            &sync_root,
                            &slug,
                            &config.time_zone(),
                            &mut file_messages,
                            photos_allowed,
                        )
                    } else {
                        Ok(None)
                    };
                    let mut file_report = files::capture_room(
                        file_ui.as_ref(),
                        &mut file_ring,
                        &remaining,
                        &chat.name,
                        &slug,
                        &sync_root,
                        today,
                        &file_messages,
                        &|| honor_pause && state::is_paused(state_dir),
                        room_budget.and_then(|budget| pass_started.checked_add(budget)),
                    );
                    count.files_pass_ms = pass_started.elapsed().as_millis() as u64;
                    count.files += file_report.captured;
                    count.files_failed += file_report.failed;
                    count.files_scroll_failed = u32::from(file_report.scroll_failed);
                    count.files_awaiting = file_report.awaiting;
                    count.files_confirmed = file_report.confirmed;
                    report.paused |= file_report.stopped;
                    // All rooms share the same manifest and download root.
                    if let Some(reason) = file_report.deferred.take() {
                        files_on = false;
                        if report.files_deferred.is_none() {
                            runtime.push_error(format!("files: no file saved: {reason}"));
                            report.files_deferred = Some(reason);
                        }
                    }
                    if let Some(reason) = file_report.state_unsaved.take() {
                        runtime.push_error(format!(
                            "files {}: no file saved in this room, the file state could not be saved: {reason}; make sure the relay's state directory is readable, writable and has free space",
                            chat.name
                        ));
                    }
                    report.files_captured += file_report.captured;
                    report.files_failed += file_report.failed;
                    report.files_dialog_refusals += file_report.dialog_refusals;
                    files_news = count.files + file_report.pending + file_report.awaiting;
                    // Notes go to the same log lines as errors; only errors
                    // keep the room from its last-read date.
                    for line in file_report.errors.iter().chain(&file_report.notes) {
                        state::log_line(state_dir, &format!("files {}: {line}", chat.name));
                    }
                    if file_report.failed > 0 {
                        runtime.push_error(format!(
                            "files {}: {} file(s) failed to capture",
                            chat.name, file_report.failed
                        ));
                    }
                    // A confirmation dialog is the operator's to answer, and
                    // after a scroll refusal a close by title may hit another
                    // window; the line above says which.
                    if file_report.keep_windows {
                        state::log_line(
                            state_dir,
                            &format!("files {}: room windows left open, not closed", chat.name),
                        );
                        open_windows.clear();
                    }
                    // Persist ring after each room's capture to avoid re-promoting the
                    // same files if a crash happens before the end-of-cycle save.
                    if let Err(err) = file_ring.save(state_dir) {
                        state::log_line(
                            state_dir,
                            &format!("cannot persist file ring after {}: {err}", chat.name),
                        );
                        // Not durable, so not complete.
                        file_report
                            .errors
                            .push(format!("cannot persist file ring: {err}"));
                    }
                    // Only a complete, durable pass can establish absence.
                    // Photo failures are counted outside the file report.
                    let mut complete_pass = count.files_failed == 0
                        && files::room_collected(&file_report, &file_ring, &chat.name);
                    let outcome = match pending {
                        Ok(Some(plan)) if complete_pass => plan
                            .finish(&sync_root, &slug, &file_messages, &file_report.expired_rows)
                            .map(Some),
                        Ok(_) => Ok(None),
                        Err(reason) => Err(reason),
                    };
                    match outcome {
                        Ok(Some(note)) => {
                            state::log_line(state_dir, &format!("files {}: {note}", chat.name));
                        }
                        Err(reason) => {
                            let reason = collection_attachment_error(&reason);
                            let message = format!("files {}: {reason}", chat.name);
                            state::log_line(state_dir, &message);
                            runtime.push_error(message);
                            complete_pass = false;
                        }
                        Ok(None) => {}
                    }
                    files_collected = Some(complete_pass);
                }
                let finished = read_complete(
                    transcript_read,
                    envelopes_written,
                    config.files.enabled && room_files,
                    files_collected,
                );
                // Historical imports count towards the user's totals, but
                // only the live read and file pass test the sidebar rule.
                let read_news = count.new > 0;
                let room_news = read_news || files_news > 0;
                if let Some(export) = export
                    .filter(|_| transcript_read && envelopes_written && dialog_left_open.is_none())
                {
                    let result = if !can_close
                        || open_windows.is_empty()
                        || file_ring.has_awaiting()
                        || file_ring.read_error.is_some()
                        || report.paused
                        || (honor_pause && state::is_paused(state_dir))
                    {
                        Err(
                            "Export skipped. Check the driver, pending saves and collection state."
                                .into(),
                        )
                    } else {
                        crate::import_export::collect_export(
                            config, state_dir, client, &export, &chat.name, &slug,
                        )
                    };
                    match result {
                        Ok((import, evidence)) => {
                            let english = match evidence {
                                crate::export_parser::EnglishEvidence::DriverLabels => {
                                    "driver-labels"
                                }
                                crate::export_parser::EnglishEvidence::Confirmed => "confirmed",
                                crate::export_parser::EnglishEvidence::UnnamedDeletion => {
                                    "undated-deletion"
                                }
                            };
                            count.new += import.written;
                            report.new_messages += import.written;
                            state::log_line(
                                state_dir,
                                &format!(
                                    "export: english={english} written={} times={} files={} photos={}",
                                    import.written,
                                    import.times,
                                    import.attachments.files,
                                    import.attachments.photos
                                ),
                            );
                        }
                        Err(failure) => {
                            use crate::native::ExportError;
                            let (reason, stop) = match failure {
                                ExportError::Window(reason) => (reason, true),
                                ExportError::Local(reason) => (reason, false),
                                ExportError::MenuClosed => {
                                    exports_paused = true;
                                    ("[REFUSED] Chatroom Settings was unavailable. The room menu was closed. Further exports will wait until the next collection.".into(), false)
                                }
                            };
                            // The read is already filed. Report this separately
                            // from read failures, even if the UI is blocked.
                            let mut error = format!("export {}: {reason}", chat.name);
                            if export.pending() {
                                error.push_str(" Check the window and export folder. Run akakao status before clearing this room's marker.");
                            }
                            if stop {
                                open_windows.clear();
                                driver_blocked(&mut report, runtime, state_dir, error);
                            } else {
                                state::log_line(state_dir, &error);
                                runtime.push_error(error);
                            }
                        }
                    }
                }
                if finished {
                    last_read.record(&slug, &chat.name, read_day);
                } else {
                    complete = false;
                }
                if let Some(history) = &mut observations {
                    if room_news {
                        history.clean.remove(&slug);
                    }
                }
                if would_skip && read_news {
                    if let Err(err) =
                        save_dump_pool(&state_dir.join("would-skip-dumps"), None, &[structure])
                    {
                        state::log_line(state_dir, &format!("cannot save would-skip structure: {err}; check state directory permissions"));
                    }
                }
                if would_skip && room_news {
                    skipped_news.push(slug.clone());
                }
            }
            Err(err) => {
                let msg = format!("read failed for {}: {err}", chat.name);
                state::log_line(state_dir, &msg);
                runtime.push_error(msg);
                count.error = Some(err.to_string());
                blocker = Some((err.blocker_cause(), err.to_string()));
                if err.title_shared() {
                    open_windows.clear();
                }
            }
        }
        // The one close path. Failures are best-effort: on the error and
        // mismatch paths the window this closes may never have opened.
        if !open_windows.is_empty() {
            let close_started = std::time::Instant::now();
            for title in &open_windows {
                // A room awaiting a Save confirmation keeps its window on
                // every outcome: the driver's close sees only a sheet
                // on that window, not a dialog that is its own window.
                if file_ring.read_error.is_some() || !file_ring.awaiting_in(title).is_empty() {
                    state::log_line(
                        state_dir,
                        &format!(
                            "files {title}: window left open: a Save confirmation is awaiting"
                        ),
                    );
                    continue;
                }
                // Refused under a sheet: left open, nothing counted.
                if let Err(err) = file_ui.close_window(title) {
                    if err.contains("[REFUSED]") {
                        state::log_line(
                            state_dir,
                            &format!("files {title}: window left open: {err}"),
                        );
                    }
                }
            }
            count.files_pass_ms = count
                .files_pass_ms
                .saturating_add(close_started.elapsed().as_millis() as u64);
        }
        report.files_pass_ms += count.files_pass_ms;
        if let Some((cause, _)) = &blocker {
            *report.causes.entry(*cause).or_default() += 1;
        }
        // Keep the previous storage failure and its night count unchanged
        // while waiting. Any actual failure still counts in this cycle.
        if blocker.is_some() || !storage_retry_deferred {
            record_failing(
                &mut rooms_failing,
                &slug,
                blocker.map_or(Ok(count.read), Err),
                &cycle_id,
                night.as_deref(),
                state_dir,
                &config.now(),
            );
        }
        on_room(&count);
        report.rooms.push(count);
        if report.collection_blocked {
            break;
        }
        // Blocked like an open menu: the files pass's dialog guards
        // must not meet a window nobody closed.
        if let Some(reason) = dialog_left_open {
            if reason.starts_with("photo download:") {
                photo_blocked(
                    &mut report,
                    runtime,
                    state_dir,
                    format!("photo {}: {reason}", chat.name),
                );
            } else {
                driver_blocked(
                    &mut report,
                    runtime,
                    state_dir,
                    format!("expand {}: {reason}", chat.name),
                );
            }
            break;
        }
    }

    // A room that owes a file (pending, or dropped and to be pressed again)
    // keeps no date, an earlier one included.
    last_read
        .rooms
        .retain(|_, room| file_ring.room_settled(&room.name));
    // The last-read dates are saved only with the dedupe state they go with.
    match dedupe.save(state_dir) {
        Ok(()) => {
            if let Err(err) = last_read.save(state_dir) {
                complete = false;
                state::log_line(
                    state_dir,
                    &format!(
                        "cannot persist {}: {err}; the rooms read this cycle keep their earlier last-read date; make sure the state directory is writable and has free space; the next cycle writes the dates of the rooms it reads at its end",
                        state::LastRead::path(state_dir).display()
                    ),
                );
            }
        }
        Err(err) => {
            complete = false;
            let msg = format!("cannot persist dedupe store: {err}");
            state::log_line(state_dir, &msg);
            runtime.push_error(msg);
        }
    }
    state::log_line(
        state_dir,
        &format!(
            "skip-unchanged shadow: would skip {} of {} rooms; {} had news: [{}]",
            report.rooms.iter().filter(|room| room.would_skip).count(),
            report.rooms.len(),
            skipped_news.len(),
            skipped_news.join(", ")
        ),
    );

    // Rooms whose read may have missed older messages.
    let truncated: Vec<&str> = report
        .rooms
        .iter()
        .filter(|room| room.truncated)
        .map(|room| room.slug.as_str())
        .collect();
    if !truncated.is_empty() {
        state::log_line(
            state_dir,
            &format!(
                "read truncated in {} of {} rooms (older messages may be missing): [{}]",
                truncated.len(),
                report.rooms.len(),
                truncated.join(", ")
            ),
        );
    }

    if files_on {
        if let Err(err) = file_ring.save(state_dir) {
            complete = false;
            let msg = format!("cannot persist file ring: {err}");
            state::log_line(state_dir, &msg);
            runtime.push_error(msg);
        }
    }

    if let Some(history) = observations {
        let clean = complete
            && !report.paused
            && !state::is_paused(state_dir)
            && !report.collection_blocked
            && report.rooms.len() + report.skipped_unchanged == rooms.len()
            && report
                .rooms
                .iter()
                .all(|room| room.error.is_none() && !room.truncated)
            && skipped_news.is_empty();
        if clean {
            history.save(state_dir);
        }
        state::log_line(
            state_dir,
            &format!(
                "skip-unchanged: {} rooms skipped, shadow series {}",
                report.skipped_unchanged,
                if clean { "clean" } else { "reset" }
            ),
        );
    }

    runtime.room_counts = report.rooms.clone();
    runtime.files_captured_last_cycle = report.files_captured;
    runtime.files_pass_ms_last_cycle = report.files_pass_ms;
    runtime.open_scan_ms_last_cycle = report.rooms.iter().map(|room| room.open_scan_ms).sum();
    runtime.stale_retries_last_cycle = report.rooms.iter().map(|room| room.stale_retries).sum();
    runtime.read_wait_ms_last_cycle = report.rooms.iter().map(|room| room.read_wait_ms).sum();
    runtime.read_not_ready_last_cycle = report.rooms.iter().map(|room| room.read_not_ready).sum();
    runtime.files_dialog_refusals_last_cycle = report.files_dialog_refusals;
    runtime.files_confirmed_last_cycle = report.rooms.iter().map(|room| room.files_confirmed).sum();
    runtime.truncated_last_cycle = report.rooms.iter().filter(|room| room.truncated).count() as u32;
    if file_ring.read_error.is_none() {
        runtime.files_awaiting_confirmation = file_ring.awaiting_confirmation();
    }
    runtime.last_cycle_finished = Some(runtime.now_string());
    if !report.collection_blocked {
        note_unblocked(state_dir, runtime);
    }
    report
}

/// Independent retention limit per diagnostic folder.
const DUMPS_KEPT: usize = 20;

/// Save one stale retry's structural copies (`KakaoClient::take_stale_dumps`)
/// as `stale-dumps/<local time>-<room slug>.json`, private, and keep the
/// newest `DUMPS_KEPT` (the names sort by time). The contents hold no
/// text, sender or title; the name carries the room's slug, which for an
/// ASCII title is the lowercased title, so the operator can tell the room.
fn save_stale_dumps(
    state_dir: &Path,
    slug: &str,
    dumps: &[serde_json::Value],
) -> Result<(), String> {
    // The slug names the file: anything but `[a-z0-9-]+` could reach
    // outside the folder, so nothing is written.
    if !crate::rooms::valid_slug(slug) {
        return Err(format!("refusing the room slug {slug:?} as a file name"));
    }
    crate::atomic_file::create_private_dir_all(state_dir).map_err(|e| e.to_string())?;
    save_dump_pool(&state_dir.join("stale-dumps"), Some(slug), dumps)
}

fn save_dump_pool(
    dir: &Path,
    slug: Option<&str>,
    dumps: &[serde_json::Value],
) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = dir.symlink_metadata().map_err(|e| e.to_string())?;
            if !meta.is_dir() {
                return Err("expected a private dump directory".into());
            }
            if meta.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
        }
        Err(err) => return Err(err.to_string()),
    }
    let now = state::now_local();
    let name = match slug {
        Some(slug) => format!("{}-{slug}.json", now.strftime("%Y%m%d-%H%M%S-%3f")),
        None => format!("{}.json", now.strftime("%Y%m%d-%H%M%S-%9f")),
    };
    let body = serde_json::to_vec_pretty(&serde_json::json!({ "dumps": dumps }))
        .map_err(|err| err.to_string())?;
    crate::atomic_file::write_atomic_private(&dir.join(name), &body)?;
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|err| format!("cannot list {}: {err}", dir.display()))?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    for old in &names[..names.len().saturating_sub(DUMPS_KEPT)] {
        std::fs::remove_file(dir.join(old))
            .map_err(|err| format!("cannot prune old dump: {err}"))?;
    }
    Ok(())
}

/// Record one room's cycle in the failure counts and save them at once:
/// `Ok(read)` for a read without error, else why it failed. `night` is
/// the local date of a scheduled cycle, None for a manual one.
fn record_failing(
    rooms_failing: &mut RoomsFailing,
    slug: &str,
    outcome: Result<usize, (kakao::BlockerCause, String)>,
    cycle_id: &str,
    night: Option<&str>,
    state_dir: &Path,
    now: &jiff::ZonedDateTime,
) {
    let detail = outcome.as_ref().err().cloned();
    rooms_failing.record(slug, outcome, cycle_id, now);
    let mut escalation = None;
    if let (Some(night), Some((cause, detail))) = (night, detail) {
        if let Some(nights) = rooms_failing.count_night(slug, night, now) {
            escalation = Some(format!(
                "escalated {slug}: failed {nights} nights in a row: {detail}; next step: {} You can stop collection for this room on the dashboard",
                cause.step()
            ));
        }
    }
    match (rooms_failing.save(state_dir), escalation) {
        // Announce only what the dashboard shows too.
        (Ok(()), Some(line)) => state::log_line(state_dir, &line),
        (Ok(()), None) => {}
        (Err(err), escalation) => {
            if escalation.is_some() {
                // The next failed night escalates it instead.
                if let Some(room) = rooms_failing.rooms.get_mut(slug) {
                    room.escalated_at = None;
                }
            }
            state::log_line(
                state_dir,
                &format!("cannot persist room failure counts: {err}"),
            );
        }
    }
}

/// The cycle-start chats pass: one native chats
/// pass and the NFC titles the Rooms scan would publish as ambiguous from it
/// (a configured kind that picks out one row included). A row that moves
/// while the pass reads the list can be read twice and look like a twin, so
/// when the pass marks a managed title a second pass runs and only titles
/// both mark stand (a failed second pass keeps the first's marks).
/// When the first pass fails, the marks in the last published
/// `rooms.json`. The first pass's scan comes back too, for the skip decision;
/// none when it failed.
fn ambiguity_marks(
    config: &Config,
    client: &KakaoClient,
    state_dir: &Path,
    published: Option<&crate::rooms::RoomsFile>,
) -> (
    std::collections::HashSet<String>,
    Option<crate::rooms::JoinedScan>,
) {
    match client.chats_native_at(config.now().date()) {
        Ok(scan) => {
            let first = crate::rooms::ambiguous_titles(&scan, config);
            let managed_marked = config
                .managed_chats()
                .iter()
                .any(|chat| first.contains(&crate::rooms::nfc(&chat.name)));
            if !managed_marked {
                return (first, Some(scan));
            }
            let marks = match client.chats_native_at(config.now().date()) {
                Ok(again) => {
                    let second = crate::rooms::ambiguous_titles(&again, config);
                    let confirmed: std::collections::HashSet<String> =
                        first.intersection(&second).cloned().collect();
                    if confirmed.len() < first.len() {
                        state::log_line(
                            state_dir,
                            &format!(
                                "cycle chats pass: {} ambiguity mark(s) not confirmed by a second pass; dropped",
                                first.len() - confirmed.len()
                            ),
                        );
                    }
                    confirmed
                }
                Err(err) => {
                    state::log_line(
                        state_dir,
                        &format!(
                            "cycle chats pass: the second pass failed ({err}); keeping the first pass's marks"
                        ),
                    );
                    first
                }
            };
            (marks, Some(scan))
        }
        Err(err) => {
            let marks: std::collections::HashSet<String> = published
                .iter()
                .flat_map(|file| &file.rooms)
                .filter(|room| room.ambiguous)
                .map(|room| crate::rooms::nfc(&room.name))
                .collect();
            let source = if published.is_some() {
                format!("{} marked", marks.len())
            } else {
                "none published".to_string()
            };
            state::log_line(
                state_dir,
                &format!(
                    "cycle chats pass failed ({err}); using the ambiguity marks in the last published rooms.json ({source})"
                ),
            );
            (marks, None)
        }
    }
}

// Import errors guide an operator through another preview. A collection
// pass retries the list itself and should not suggest running the CLI.
fn collection_attachment_error(reason: &str) -> String {
    let detail = reason
        .strip_suffix(" Preview again.")
        .or_else(|| reason.strip_suffix(", then preview again."))
        .unwrap_or(reason)
        .trim_end_matches('.');
    format!("{detail}. The relay will try again on the next collection pass.")
}

/// The read-complete rule: a room gets a last-read date only when everything the
/// cycle is configured to collect from it was collected: the transcript was
/// read, every new envelope was written, and, when file collection is
/// enabled in the config, the files pass ran for this room and ran to its
/// end with nothing left unhandled, nothing owed from an earlier cycle
/// included. `files_collected` is `files::room_collected` for the room's
/// pass, None when no pass ran for it, for any reason; enabled with none is
/// not complete.
fn read_complete(
    transcript_read: bool,
    envelopes_written: bool,
    files_enabled: bool,
    files_collected: Option<bool>,
) -> bool {
    transcript_read && envelopes_written && files_collected.unwrap_or(!files_enabled)
}

/// The weekday a scheduled cycle opens every room whatever its chat-list
/// row says.
const FULL_SWEEP_DAY: jiff::civil::Weekday = jiff::civil::Weekday::Sunday;

fn full_sweep_day(today: jiff::civil::Date) -> bool {
    today.weekday() == FULL_SWEEP_DAY
}

const SKIP_HISTORY: &str = "skip-unchanged.json";
const SHADOW_RUNS: u8 = 7;

/// Private, disposable evidence. Losing it costs extra reads only. Never
/// infer a series from historical logs or from the number of daily claims.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkipHistory {
    profile: String,
    clean: HashMap<String, u8>,
}

impl SkipHistory {
    fn begin(config: &Config, dir: &Path) -> Option<Self> {
        use sha2::{Digest, Sha256};

        let path = dir.join(SKIP_HISTORY);
        let input = match crate::atomic_file::open_regular(&path) {
            Ok(file) => {
                if let Err(e) = std::fs::remove_file(&path) {
                    state::log_line(
                        dir,
                        &format!(
                            "skip-unchanged: cannot reset observations: {e}; opening all rooms"
                        ),
                    );
                    return None;
                }
                Some(file)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                state::log_line(
                    dir,
                    &format!("skip-unchanged: cannot read observations: {e}; opening all rooms"),
                );
                return None;
            }
        };
        if !config.collect.skip_unchanged {
            return None;
        }
        // A different profile, changed grants, schedule or read window must
        // earn fresh observations. Exclude UI credentials from the input.
        let scope = serde_json::to_vec(&(
            &config.sync_root,
            &config.chats,
            &config.renamed_slugs,
            config.time_zone().iana_name(),
            &config.schedule,
            config.poll_interval_seconds,
            config.read_limit,
            &config.collect,
            config.files.enabled,
            config.files.photos_enabled,
        ))
        .ok()?;
        let profile = format!("{:x}", Sha256::digest(scope));
        let history = input
            .and_then(|file| serde_json::from_reader::<_, Self>(file).ok())
            .filter(|h| h.profile == profile && h.clean.values().all(|&n| n <= SHADOW_RUNS));
        Some(history.unwrap_or_else(|| Self {
            profile,
            clean: HashMap::new(),
        }))
    }

    fn can_skip(
        &self,
        slug: &str,
        last: Option<jiff::civil::Date>,
        today: jiff::civil::Date,
    ) -> bool {
        // If the machine missed Sunday, catch up at the next opportunity.
        self.clean.get(slug) == Some(&SHADOW_RUNS)
            && last.is_some_and(|date| {
                date <= today
                    && !full_sweep_day(today)
                    && crate::rooms::most_recent_weekday(today, FULL_SWEEP_DAY)
                        .is_some_and(|sunday| date >= sunday)
            })
    }

    fn observe(&mut self, slug: &str) {
        let n = self.clean.entry(slug.into()).or_default();
        *n = (*n + 1).min(SHADOW_RUNS);
    }

    fn save(&self, dir: &Path) {
        let result = serde_json::to_vec(self)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                crate::atomic_file::write_atomic_private(&dir.join(SKIP_HISTORY), &bytes)
            });
        if let Err(err) = result {
            state::log_line(
                dir,
                &format!(
                    "skip-unchanged: cannot save observations: {err}; restarting shadow checks"
                ),
            );
        }
    }
}

/// The skip-unchanged rule: a room may go unopened only when its one
/// chat-list row's date (`row_date`) is strictly earlier than the local date
/// of its last successful read, its file ring owes nothing for it
/// (`FileRing::room_settled`, the same question its last-read date asks) and
/// it is not in `rooms-failing`, and the cycle is scheduled on a day other than
/// the full sweep's. Never read, or no usable row, never skips.
fn would_skip(
    row_date: Option<jiff::civil::Date>,
    last_read: Option<jiff::civil::Date>,
    files_owed: bool,
    failing: bool,
    scheduled: bool,
    today: jiff::civil::Date,
) -> bool {
    scheduled
        && !full_sweep_day(today)
        && !files_owed
        && !failing
        && matches!((row_date, last_read), (Some(row), Some(read)) if row < read)
}

/// The parsed last-activity date of the one scanned row that is `chat`
/// (same NFC title, and same kind when one is configured), unless the cycle
/// marked the title ambiguous. No row, several rows or an unparsed label is
/// none.
fn row_date(
    scan: &crate::rooms::JoinedScan,
    ambiguous: &std::collections::HashSet<String>,
    chat: &ChatConfig,
) -> Option<jiff::civil::Date> {
    let title = crate::rooms::nfc(&chat.name);
    if ambiguous.contains(&title) {
        return None;
    }
    let mut rows = scan.rooms.iter().filter(|row| {
        crate::rooms::nfc(&row.title) == title && (chat.kind.is_none() || row.kind == chat.kind)
    });
    match (rows.next(), rows.next()) {
        (Some(row), None) => row.last_activity,
        _ => None,
    }
}

#[cfg(test)]
type ReadClock = Box<dyn Fn() -> jiff::ZonedDateTime>;

#[cfg(test)]
thread_local! {
    static TEST_READ_CLOCK: std::cell::RefCell<Option<ReadClock>> = const { std::cell::RefCell::new(None) };
    static DURING_SCHEDULE_REFRESH: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    /// Stands in for today's local date in the skip decision and read dates
    /// (tests only).
    static TEST_TODAY: std::cell::Cell<Option<jiff::civil::Date>> =
        const { std::cell::Cell::new(None) };
}

fn message_reference(config: &Config) -> jiff::ZonedDateTime {
    #[cfg(test)]
    if let Some(now) = TEST_READ_CLOCK.with_borrow(|clock| clock.as_ref().map(|now| now())) {
        return now;
    }
    config.now()
}

/// The local date for the skip decision and last-read dates.
fn read_date(today: jiff::civil::Date) -> jiff::civil::Date {
    #[cfg(test)]
    if let Some(day) = TEST_TODAY.with(std::cell::Cell::get) {
        return day;
    }
    today
}

fn registry_blocked(
    report: &mut CycleReport,
    runtime: &mut RuntimeInfo,
    state_dir: &Path,
    error: String,
) {
    runtime.driver_block = None;
    report.collection_blocked = true;
    runtime.last_cycle_finished = Some(runtime.now_string());
    note_block(state_dir, runtime, &error);
}

// A photo journal blocks input independently of driver readiness. Remember
// exactly which block it caused so review cannot release a later, different one.
fn photo_blocked(
    report: &mut CycleReport,
    runtime: &mut RuntimeInfo,
    state_dir: &Path,
    error: String,
) {
    runtime.photo_block = Some(error.clone());
    registry_blocked(report, runtime, state_dir, error);
}

fn refresh_photo_review(state_dir: &Path, runtime: &mut RuntimeInfo) {
    if runtime.photo_block.is_none() || files::photos::pending(state_dir) {
        return;
    }
    let reviewed = runtime.photo_block.take();
    if runtime.driver_block.is_none() && runtime.block_logged == reviewed {
        note_unblocked(state_dir, runtime);
    }
}

fn driver_blocked(
    report: &mut CycleReport,
    runtime: &mut RuntimeInfo,
    state_dir: &Path,
    error: String,
) {
    report.collection_blocked = true;
    runtime.driver_block = Some(error.clone());
    runtime.kakao_ready = Some(false);
    runtime.kakao_detail = Some(error.clone());
    runtime.last_cycle_finished = Some(runtime.now_string());
    note_block(state_dir, runtime, &error);
}

/// Log a block (and push it to the error tail) once per state;
/// retries in the same state stay quiet.
pub(crate) fn note_block(state_dir: &Path, runtime: &mut RuntimeInfo, reason: &str) {
    if runtime.block_logged.as_deref() == Some(reason) {
        return;
    }
    state::log_line(state_dir, &format!("collection blocked: {reason}"));
    runtime.push_error(reason.to_string());
    runtime.block_logged = Some(reason.to_string());
}

/// The heartbeat keeps running while the rename journal needs recovery.
pub(crate) fn rename_blocks_collection(
    dir: &Path,
    runtime: &std::sync::RwLock<RuntimeInfo>,
) -> bool {
    if !crate::room_rename::pending(dir) {
        return false;
    }
    note_block(
        dir,
        &mut runtime.write().unwrap(),
        crate::room_rename::BLOCK,
    );
    true
}

/// The retry delay after a block, doubling from `BLOCK_RETRY_MIN` up to
/// `BLOCK_RETRY_MAX` until a cycle runs unblocked.
#[derive(Debug, Default)]
struct BlockBackoff {
    next: Option<Duration>,
}

impl BlockBackoff {
    fn next_delay(&mut self) -> Duration {
        let delay = self.next.unwrap_or(BLOCK_RETRY_MIN);
        self.next = Some((delay * 2).min(BLOCK_RETRY_MAX));
        delay
    }
}

fn idle_probe(config: &Config, config_path: &Path, dir: &Path, driver: &Path) -> bool {
    config.send.enabled
        && crate::native::check_export_ui_with(driver, dir, |_| {
            kakao::idle_ready(driver, || {
                crate::send_queue::has_pending_send(config, dir)
                    && config.check_disk(config_path).is_ok()
                    && !crate::send_queue::dispatch_held(dir)
            })
        })
        .is_ok()
}

/// A blocked manual attempt or yesterday's daily run can otherwise hold
/// sends until the next scheduled collection. No runtime lock spans I/O.
#[derive(Default)]
struct IdleRecovery {
    backoff: BlockBackoff,
    retry: Option<std::time::Instant>,
}

impl IdleRecovery {
    fn check(
        &mut self,
        dir: &Path,
        runtime: &std::sync::RwLock<RuntimeInfo>,
        now: std::time::Instant,
        probe: impl FnOnce() -> bool,
    ) {
        let reason = {
            let rt = runtime.read().unwrap();
            rt.driver_block
                .clone()
                .filter(|r| rt.block_logged.as_ref() == Some(r))
        };
        let Some(reason) = reason else {
            *self = Self::default();
            return;
        };
        if crate::send_queue::dispatch_held(dir) {
            return;
        }
        if self.retry.is_none() {
            self.retry = Some(now + self.backoff.next_delay());
            return;
        }
        if !retry_ready(now, self.retry) {
            return;
        }
        self.retry = Some(now + self.backoff.next_delay());
        if !probe() || crate::send_queue::dispatch_held(dir) {
            return;
        }
        let mut rt = runtime.write().unwrap();
        if rt.block_logged.as_ref() == Some(&reason) && rt.driver_block.as_ref() == Some(&reason) {
            rt.kakao_ready = Some(true);
            rt.kakao_detail = Some("KakaoTalk is ready".into());
            note_unblocked(dir, &mut rt);
            *self = Self::default();
        }
    }
}

/// Any cycle that ends unblocked, scheduled or manual, ends the logged block
/// state, so the next block is logged again.
fn note_unblocked(state_dir: &Path, runtime: &mut RuntimeInfo) {
    runtime.photo_block = None;
    runtime.driver_block = None;
    if runtime.block_logged.take().is_some() {
        state::log_line(state_dir, "collection unblocked");
    }
}

/// After a scheduled cycle: the delay before the next attempt when it was
/// blocked; a cycle that ran unblocked resets the backoff. Reset on an
/// unblocked cycle, not on every cycle start: a block between rooms would
/// otherwise re-read the earlier rooms every minute.
fn after_scheduled_cycle(report: &CycleReport, backoff: &mut BlockBackoff) -> Option<Duration> {
    if report.collection_blocked {
        return Some(backoff.next_delay());
    }
    *backoff = BlockBackoff::default();
    None
}

/// A block before any cycle starts (a failed `resolve` before the claim, a
/// config that does not load): logged once per state, retried after the
/// backoff.
fn blocked_before_cycle(
    error: &str,
    backoff: &mut BlockBackoff,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
) -> Duration {
    if !error.starts_with(CONFIG_BLOCK) {
        runtime.driver_block = Some(error.to_owned());
    }
    note_block(state_dir, runtime, error);
    backoff.next_delay()
}

// A failed claim blocks collection only. Preserve the driver's send gate.
fn daily_claim_failed(
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
    err: &str,
    backoff: &mut BlockBackoff,
) -> Option<Duration> {
    let reason = format!(
        "cannot claim daily run: {err}. Check free space and write access to the state directory. Collection will retry automatically."
    );
    let report = state_blocked(state_dir, runtime, &reason);
    after_scheduled_cycle(&report, backoff)
}

const CONFIG_BLOCK: &str = "cannot load config: ";

/// Load the config for one loop pass. A config that does not load blocks
/// like a cycle does: logged once per state and retried after the backoff.
/// A load that succeeds resets that backoff and ends a config block (no
/// cycle may follow for hours in daily mode, and the send queue waits on
/// it). When the config block had replaced another block (KakaoTalk's),
/// that block is back instead: only a cycle that runs unblocked ends it,
/// and the send queue keeps waiting meanwhile.
fn load_config(
    path: &Path,
    backoff: &mut BlockBackoff,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
) -> Result<Config, Duration> {
    let config_blocked = |runtime: &RuntimeInfo| {
        runtime
            .block_logged
            .as_deref()
            .is_some_and(|reason| reason.starts_with(CONFIG_BLOCK))
    };
    match Config::load(path) {
        Ok(config) => {
            *backoff = BlockBackoff::default();
            // A fresh snapshot resolves a failed under-lock config recheck
            // even if the next collection is hours away.
            if runtime.collection_error.as_deref() == Some(crate::config::CONFIG_CHANGED) {
                runtime.collection_error = None;
            }
            if config_blocked(runtime) {
                match runtime.block_under_config.take() {
                    Some(earlier) => note_block(state_dir, runtime, &earlier),
                    None => note_unblocked(state_dir, runtime),
                }
            }
            // This runs on every scheduler tick, including days with no
            // collection due. Check after restoring a block hidden by config.
            refresh_photo_review(state_dir, runtime);
            Ok(config)
        }
        Err(err) => {
            if !config_blocked(runtime) {
                runtime.block_under_config = runtime.block_logged.clone();
            }
            Err(blocked_before_cycle(
                &format!("{CONFIG_BLOCK}{err}"),
                backoff,
                state_dir,
                runtime,
            ))
        }
    }
}

/// Present once the note below is in the log.
const KMSG_NOTE_MARKER: &str = "kmsg-note-logged";

/// The one log line for a migrated `kmsg:` block, once and not again
/// after a restart. The block itself stays: `Config::save` rewrites
/// the whole file, so dropping it there would cost the file its comments.
/// `logged` covers a marker that cannot be written, since the loop calls this
/// every pass.
fn log_kmsg_note_once(config: &Config, logged: &mut bool, state_dir: &Path) {
    if *logged {
        return;
    }
    if let Some(note) = &config.kmsg_note {
        *logged = true;
        let marker = state_dir.join(KMSG_NOTE_MARKER);
        if marker.exists() {
            return;
        }
        // A note that did not reach the log is tried again at the next start.
        if state::try_log_line(state_dir, note).is_ok() {
            let _ = std::fs::write(marker, state::now_local_string());
        }
    }
}

/// Whether the send queue runs on this loop pass: `send.enabled`, a
/// heartbeat interval since the last attempt, no cycle in this pass, not
/// paused, and no driver, config or rename block. A collection state
/// failure alone does not disable the send queue.
fn send_queue_due(
    config: &Config,
    runtime: &RuntimeInfo,
    ran_cycle: bool,
    paused: bool,
    last_attempt: Option<std::time::Instant>,
) -> bool {
    config.send.enabled
        && !ran_cycle
        && !paused
        && runtime.block_logged.is_none()
        && last_attempt
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(HEARTBEAT_INTERVAL_SECONDS))
}

/// Whether to log the daily claim line: always outside a block, once per day
/// while one persists (every retry re-claims the day).
fn claim_line_due(
    runtime: &RuntimeInfo,
    last_logged: &mut Option<jiff::civil::Date>,
    today: jiff::civil::Date,
) -> bool {
    let due = (runtime.block_logged.is_none() && runtime.collection_error.is_none())
        || *last_logged != Some(today);
    if due {
        *last_logged = Some(today);
    }
    due
}

/// Chat windows one room's read can leave open when files or long-message
/// expansion made it a `--keep-window` read (`kept`): its own title
/// always, plus the title the read actually opened when the search resolved
/// to a different room. The poller
/// closes exactly these, in one place after the per-room block, whatever the
/// outcome was — an interrupted cycle leaving windows open makes the
/// next rooms' reads fail too.
fn windows_to_close(kept: bool, room: &str, opened: Option<&str>) -> Vec<String> {
    if !kept {
        return Vec::new();
    }
    let mut out = vec![room.to_string()];
    if let Some(opened) = opened.filter(|opened| *opened != room) {
        out.push(opened.to_string());
    }
    out
}

/// Take the shortest suffix containing `read_limit` non-photo-only rows,
/// or the whole read if there are fewer. Interleaved photos do not displace
/// text or file occurrences. The window remains capped at MAX_READ_LIMIT.
fn read_window(messages: &[RawMessage], read_limit: usize) -> &[RawMessage] {
    let limit = crate::config::MAX_READ_LIMIT as usize;
    let tail = &messages[messages.len().saturating_sub(limit)..];
    let mut remaining = read_limit;
    let mut start = tail.len();
    while start > 0 && remaining > 0 {
        start -= 1;
        if !tail[start].is_photo_only() {
            remaining -= 1;
        }
    }
    &tail[start..]
}

/// For each message in `messages`, in the same order, the 1-based count of
/// how many messages up to and including it share its `(time, sender, text)`.
/// Feeds `occurrence` into the envelope builder so identical messages within
/// one read window get distinct ids.
///
/// Keyed on the same normalization the envelope id hashes on
/// (`normalize_hash_input`), not the raw author/body: two reads of the
/// "same" message can differ only by whitespace or Unicode normalization
/// form, and keying on raw text would give both occurrence 1, which then
/// collide on one hash and silently drop the second.
fn occurrence_counts(messages: &[RawMessage]) -> Vec<u32> {
    let mut seen: HashMap<(String, String, String), u32> = HashMap::new();
    messages
        .iter()
        .map(|raw| {
            let key = (
                kakao::identity_time_key(raw, None),
                kakao::normalize_hash_input(&raw.author),
                kakao::normalize_hash_input(&raw.body),
            );
            let count = seen.entry(key).or_insert(0);
            *count += 1;
            *count
        })
        .collect()
}

/// name -> slug for every managed room. Slugs published in rooms.json win
/// (so envelope `room_slug` matches the bus contract); remaining config
/// rooms get deterministic slugs that avoid collisions with those.
pub(crate) fn build_slug_map(
    config: &Config,
    sync_root: &Path,
) -> Result<HashMap<String, String>, String> {
    Ok(assigned_slugs(
        config,
        crate::rooms::read_rooms_file(sync_root)?.as_ref(),
    ))
}

fn assigned_slugs(
    config: &Config,
    published: Option<&crate::rooms::RoomsFile>,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut taken = std::collections::HashSet::new();
    if let Some(file) = published {
        for room in &file.rooms {
            map.insert(room.name.clone(), room.slug.clone());
            taken.insert(room.slug.clone());
        }
    }
    for (name, slug) in &config.renamed_slugs {
        taken.insert(slug.clone());
        map.insert(name.clone(), slug.clone());
    }
    for chat in &config.chats {
        if !map.contains_key(&chat.name) {
            let slug = crate::rooms::slug_for(&chat.name, &taken);
            taken.insert(slug.clone());
            map.insert(chat.name.clone(), slug);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Daemon loop

/// Scheduler decision used by the long-running loop and wiring-level tests.
/// A paused relay never reports a collection due, leaving a daily claim for
/// the next resume check.
pub fn collection_due(
    config: &Config,
    state_dir: &Path,
    now: &jiff::ZonedDateTime,
    legacy_elapsed: Option<std::time::Duration>,
) -> bool {
    if state::is_paused(state_dir) {
        return false;
    }
    if let Some(minutes) = config.schedule_minutes() {
        let zone = config.time_zone();
        let today = now.with_time_zone(zone.clone()).date();
        !state::is_daily_claimed(state_dir, today)
            && *now >= state::schedule_at(today, minutes, &zone)
    } else {
        legacy_elapsed.is_none_or(|elapsed| {
            elapsed >= std::time::Duration::from_secs(config.poll_interval_seconds)
        })
    }
}

pub fn retry_ready(now: std::time::Instant, next_attempt: Option<std::time::Instant>) -> bool {
    next_attempt.is_none_or(|deadline| now >= deadline)
}

/// A pause may already have been lifted by the time the scheduler checks.
/// Only a pause or block that left rooms undecided releases the claim.
pub fn should_unclaim_interrupted_daily(
    config: &Config,
    report: &CycleReport,
    _state_dir: &Path,
) -> bool {
    (report.paused || report.collection_blocked)
        && report.rooms.len() + report.skipped_unchanged < config.managed_chats().len()
}

/// Blocking loop: keep the daemon/UI alive and emit a liveness heartbeat every
/// 60 seconds. Collection is claimed and executed at most once per local date;
/// when the process wakes after 03:00 it catches up that day's unclaimed run.
/// The pause flag is checked before claiming, so a paused due run remains
/// available for resume.
pub fn run_loop(
    config_path: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    runtime: std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
) {
    runtime.write().unwrap().started_at = Some(state::now_local_string());
    let mut starting = true;
    // Listed before the first cycle reaches the ring.
    if let Ok(pending) = files::pending_confirmations(&state_dir) {
        runtime.write().unwrap().files_awaiting_confirmation = pending;
    }
    {
        let heartbeat_config = config_path.clone();
        let heartbeat_state = state_dir.clone();
        let heartbeat_runtime = runtime.clone();
        std::thread::spawn(move || {
            heartbeat_loop(heartbeat_config, heartbeat_state, heartbeat_runtime);
        });
    }
    let mut last_legacy_cycle: Option<std::time::Instant> = None;
    let mut next_legacy_attempt: Option<std::time::Instant> = None;
    let mut next_daily_attempt: Option<std::time::Instant> = None;
    let mut last_send_attempt: Option<std::time::Instant> = None;
    let mut backoff = BlockBackoff::default();
    let mut config_backoff = BlockBackoff::default();
    let mut recovery = IdleRecovery::default();
    let mut claim_logged: Option<jiff::civil::Date> = None;
    let mut kmsg_note_logged = false;
    loop {
        state::refresh_contention(&state_dir, &runtime);
        // Hold from config snapshot through collection and queue processing.
        // A rename must not let an old snapshot recreate the old room.
        let snapshot = crate::room_rename::SNAPSHOT
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if rename_blocks_collection(&state_dir, &runtime) {
            drop(snapshot);
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        let loaded = load_config(
            &config_path,
            &mut config_backoff,
            &state_dir,
            &mut runtime.write().unwrap(),
        );
        let config = match loaded {
            Ok(cfg) => cfg,
            Err(delay) => {
                drop(snapshot);
                std::thread::sleep(delay);
                continue;
            }
        };
        if starting {
            starting = false;
            match state::prune_daily_claims(&state_dir, config.now().date()) {
                Ok(0) => {}
                Ok(removed) => state::log_line(
                    &state_dir,
                    &format!("removed {removed} daily claim marker(s) older than 30 days"),
                ),
                Err(err) => state::log_line(
                    &state_dir,
                    &format!(
                        "old daily claim markers were not all removed: {err}; collection is unaffected; check the permissions of the state directory; the next start tries again"
                    ),
                ),
            }
        }
        log_kmsg_note_once(&config, &mut kmsg_note_logged, &state_dir);
        if let Err(err) = state::ensure_bus_dirs(&config.sync_root()) {
            let msg = format!("cannot create sync bus dirs: {err}");
            state::log_line(&state_dir, &msg);
            runtime.write().unwrap().push_error(msg);
        }

        // A manual run queued by the UI. Deliberately outside every pause and
        // schedule check: pause stops the schedule and sending, not an
        // operator asking for messages now, and a manual run never claims or
        // releases the daily run.
        run_pending_manual(&config, &state_dir, &runtime, |rooms| {
            let client = KakaoClient::resolve(&config).map_err(|err| err.to_string())?;
            run_cycle(
                &config,
                &client,
                &state_dir,
                &runtime,
                Cycle::Manual(rooms, Some(&config_path)),
            );
            Ok(())
        });

        let now = config.now();
        let elapsed = last_legacy_cycle.map(|last| last.elapsed());
        let daily_due = config.schedule.is_some()
            && retry_ready(std::time::Instant::now(), next_daily_attempt)
            && collection_due(&config, &state_dir, &now, elapsed);
        let legacy_due = config.schedule.is_none()
            && !state::is_paused(&state_dir)
            && next_legacy_attempt.is_none_or(|deadline| std::time::Instant::now() >= deadline);
        let mut ran_cycle = false;

        if daily_due && !state::is_paused(&state_dir) {
            // Resolve first, then re-check pause immediately before the atomic
            // claim. A failed probe never consumes a daily run.
            mark_cycle_started(&config, &runtime, "scheduled");
            match KakaoClient::resolve(&config) {
                Ok(client) if !state::is_paused(&state_dir) => {
                    let today = now.date();
                    match state::claim_daily_run(&state_dir, today) {
                        Ok(true) => {
                            if claim_line_due(&runtime.read().unwrap(), &mut claim_logged, today) {
                                state::log_line(
                                    &state_dir,
                                    &format!("claimed daily run for {today}"),
                                );
                            }
                            let report = run_cycle(
                                &config,
                                &client,
                                &state_dir,
                                &runtime,
                                Cycle::Scheduled(&config_path),
                            );
                            if should_unclaim_interrupted_daily(&config, &report, &state_dir) {
                                if !state::unclaim_daily_run(&state_dir, today)
                                    && state::is_daily_claimed(&state_dir, today)
                                {
                                    let error = format!(
                                        "cannot release blocked daily claim for {today}; collection cannot retry until the claim is released"
                                    );
                                    state::log_line(&state_dir, &error);
                                    runtime.write().unwrap().push_error(error);
                                }
                                refresh_runtime_now(&config, &state_dir, &runtime);
                            }
                            next_daily_attempt = after_scheduled_cycle(&report, &mut backoff)
                                .map(|delay| std::time::Instant::now() + delay);
                            ran_cycle = true;
                        }
                        Ok(false) => mark_cycle_finished(&runtime),
                        Err(err) => {
                            next_daily_attempt = daily_claim_failed(
                                &state_dir,
                                &mut runtime.write().unwrap(),
                                &err,
                                &mut backoff,
                            )
                            .map(|delay| std::time::Instant::now() + delay);
                        }
                    }
                }
                Ok(_) => mark_cycle_finished(&runtime),
                Err(err) => {
                    mark_cycle_finished(&runtime);
                    let delay = {
                        let mut rt = runtime.write().unwrap();
                        // A missing driver is a KakaoTalk-level block:
                        // publish it like an in-cycle block.
                        rt.kakao_ready = Some(false);
                        rt.kakao_detail = Some(err.to_string());
                        blocked_before_cycle(&err.to_string(), &mut backoff, &state_dir, &mut rt)
                    };
                    next_daily_attempt = Some(std::time::Instant::now() + delay);
                }
            }
        } else if legacy_due && !state::is_paused(&state_dir) {
            mark_cycle_started(&config, &runtime, "scheduled");
            let delay = match KakaoClient::resolve(&config) {
                Ok(client) => {
                    let report = run_cycle(
                        &config,
                        &client,
                        &state_dir,
                        &runtime,
                        Cycle::Scheduled(&config_path),
                    );
                    ran_cycle = true;
                    last_legacy_cycle = Some(std::time::Instant::now());
                    after_scheduled_cycle(&report, &mut backoff)
                        .unwrap_or(std::time::Duration::from_secs(config.poll_interval_seconds))
                }
                Err(err) => {
                    mark_cycle_finished(&runtime);
                    let mut rt = runtime.write().unwrap();
                    rt.kakao_ready = Some(false);
                    rt.kakao_detail = Some(err.to_string());
                    blocked_before_cycle(&err.to_string(), &mut backoff, &state_dir, &mut rt)
                }
            };
            next_legacy_attempt = Some(std::time::Instant::now() + delay);
            runtime.write().unwrap().next_poll_at = Some(state::fmt_time(
                &(config.now() + jiff::SignedDuration::from_secs(delay.as_secs() as i64)),
            ));
        }

        if config.send.enabled
            && !ran_cycle
            && config.schedule.is_some()
            && !collection_due(&config, &state_dir, &now, elapsed)
        {
            recovery.check(&state_dir, &runtime, std::time::Instant::now(), || {
                let Ok(_workflow) = kakao::WORKFLOW.try_lock() else {
                    return false;
                };
                KakaoClient::resolve(&config).is_ok_and(|client| {
                    idle_probe(&config, &config_path, &state_dir, client.driver())
                })
            });
        } else {
            recovery = IdleRecovery::default();
        }
        // Sending remains independent of collection cadence and is still
        // completely gated by send.enabled.
        let send_due = send_queue_due(
            &config,
            &runtime.read().unwrap(),
            ran_cycle,
            crate::send_queue::dispatch_held(&state_dir),
            last_send_attempt,
        );
        if send_due {
            last_send_attempt = Some(std::time::Instant::now());
            if let Ok(client) = KakaoClient::resolve(&config) {
                crate::send_queue::process_queue(&config, &client, &state_dir, &config_path);
            }
        }

        if ran_cycle && config.schedule.is_none() && next_legacy_attempt.is_none() {
            next_legacy_attempt = Some(
                std::time::Instant::now()
                    + std::time::Duration::from_secs(config.poll_interval_seconds),
            );
        }
        drop(snapshot);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn take_pending_manual(rt: &mut RuntimeInfo) -> Option<Vec<String>> {
    let names = rt.pending_manual.take()?;
    begin_cycle(rt, "manual");
    if let Some(op) = rt.manual_active.as_mut() {
        op.state = ManualState::Running;
    }
    Some(names)
}

fn run_pending_manual(
    config: &Config,
    state_dir: &Path,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
    collect: impl FnOnce(&[&ChatConfig]) -> Result<(), String>,
) {
    // Never expose an idle gap between consuming the queue and resolving.
    let Some(names) = take_pending_manual(&mut runtime.write().unwrap()) else {
        return;
    };
    let result = select_rooms(config, &names).and_then(|rooms| collect(&rooms));
    let mut rt = runtime.write().unwrap();
    // A cycle that started already published its own outcome. A newer
    // request may even be queued. Only settle an unfinished start here.
    if rt
        .manual_active
        .as_ref()
        .is_none_or(|op| op.state != ManualState::Running)
    {
        return;
    }
    let err = result.err().unwrap_or_else(|| {
        "No manual cycle started. Check collector availability and storage access.".into()
    });
    let msg = format!("manual collection not started: {err}");
    rt.cycle_in_progress = false;
    rt.last_cycle_finished = Some(rt.now_string());
    if let Some(mut op) = rt.manual_active.take() {
        op.state = ManualState::FailedToStart;
        op.error = Some(err);
        rt.last_manual = Some(op);
    }
    rt.push_error(msg.clone());
    drop(rt);
    state::log_line(state_dir, &msg);
}

/// One manual cycle over `rooms`: pause is ignored, the daily claim is never
/// touched, and the send queue is left to the scheduled path.
pub fn run_manual_cycle(
    config: &Config,
    rooms: &[&ChatConfig],
    client: &KakaoClient,
    state_dir: &Path,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
) -> CycleReport {
    run_cycle(
        config,
        client,
        state_dir,
        runtime,
        Cycle::Manual(rooms, None),
    )
}

enum Cycle<'a> {
    Manual(&'a [&'a ChatConfig], Option<&'a Path>),
    Scheduled(&'a Path),
}

fn run_cycle(
    config: &Config,
    client: &KakaoClient,
    state_dir: &Path,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
    cycle: Cycle<'_>,
) -> CycleReport {
    // Keep the store exclusive through publication of the cycle record.
    // A competing process must not publish a blocked record over ours.
    let manual = matches!(cycle, Cycle::Manual(..));
    let kind = if manual { "manual" } else { "scheduled" };
    let collector = match state::collection_lock(state_dir) {
        Ok(lock) => lock,
        Err(reason) => {
            let mut rt = runtime.write().unwrap();
            rt.cycle_kind = Some(kind);
            return state_blocked(state_dir, &mut rt, &reason);
        }
    };
    // A second relay can have committed a rename since our snapshot.
    // Revalidate under the cross-process lock, before any UI or store work.
    if rename_blocks_collection(state_dir, runtime) {
        return state_blocked(
            state_dir,
            &mut runtime.write().unwrap(),
            crate::room_rename::BLOCK,
        );
    }
    let config_path = match cycle {
        Cycle::Scheduled(path) => Some(path),
        Cycle::Manual(_, path) => path,
    };
    if let Some(path) = config_path {
        if let Err(reason) = config.check_disk(path) {
            return state_blocked(state_dir, &mut runtime.write().unwrap(), &reason);
        }
    }
    // Held for the whole cycle, including the trailing process_queue below,
    // so no UI-driven scan/add/send-test can interleave with a running cycle.
    let _workflow = crate::kakao::WORKFLOW
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    mark_cycle_started(config, runtime, kind);
    runtime.write().unwrap().room_counts.clear();
    let managed = config.managed_chats();
    let (rooms, honor_pause): (&[&ChatConfig], bool) = match cycle {
        Cycle::Manual(rooms, _) => (rooms, false),
        Cycle::Scheduled(_) => (&managed, true),
    };
    let names = rooms
        .iter()
        .map(|chat| chat.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if manual {
        state::log_line(state_dir, &format!("manual collection started: {names}"));
    }
    let mut cycle_runtime = runtime.read().unwrap().clone();
    let report = poll_rooms(
        config,
        rooms,
        client,
        state_dir,
        &mut cycle_runtime,
        honor_pause,
        // Fill the dashboard table room by room instead of only at the end.
        &mut |count| {
            let mut rt = runtime.write().unwrap();
            rt.room_counts.push(count.clone());
            if manual {
                if let Some(op) = rt.manual_active.as_mut() {
                    op.attempted += 1;
                    op.failed += usize::from(count.error.is_some());
                }
            }
        },
    );
    // Every envelope and manifest line of the cycle is on disk; the send
    // queue has not run yet.
    publish_cycle_record(config, state_dir, &mut cycle_runtime, manual, &report);
    drop(collector);
    cycle_runtime.cycle_in_progress = false;
    refresh_schedule_runtime(config, state_dir, &mut cycle_runtime);
    *runtime.write().unwrap() = cycle_runtime;
    if manual {
        state::log_line(
            state_dir,
            &format!(
                "manual collection finished: {} room(s), {} new, {} truncated, blocked={}",
                report.rooms.len(),
                report.new_messages,
                report.rooms.iter().filter(|room| room.truncated).count(),
                report.collection_blocked
            ),
        );
    } else if let Cycle::Scheduled(config_path) = cycle {
        if !report.collection_blocked && !state::is_paused(state_dir) {
            crate::send_queue::process_queue(config, client, state_dir, config_path);
        }
    }
    report
}

/// Publish `status/last-cycle.json` for a cycle that ran and keep its
/// summary for the heartbeat and the dashboard. Only
/// `run_cycle` calls it, so an attempt that never started a cycle writes
/// nothing. A failed write is logged and changes nothing else.
fn publish_cycle_record(
    config: &Config,
    state_dir: &Path,
    runtime: &mut RuntimeInfo,
    manual: bool,
    report: &CycleReport,
) {
    let rooms_failed = report
        .rooms
        .iter()
        .filter(|room| room.error.is_some())
        .count();
    let finished_at = runtime
        .last_cycle_finished
        .clone()
        .unwrap_or_else(|| config.now_string());
    let entry = CycleEntry {
        cycle_id: cycle_record::new_cycle_id(),
        kind: if manual {
            CycleKind::Manual
        } else {
            CycleKind::Scheduled
        },
        outcome: if report.collection_blocked {
            CycleOutcome::Blocked
        } else if report.paused {
            CycleOutcome::Paused
        } else {
            CycleOutcome::Completed
        },
        started_at: runtime
            .last_cycle_started
            .clone()
            .unwrap_or_else(|| finished_at.clone()),
        finished_at,
        rooms_read: report.rooms.len() - rooms_failed,
        rooms_failed,
        new_messages: report.new_messages,
        files_captured: report.files_captured,
    };
    // Even a block before the first room has a cycle ID. The last collecting
    // summary may still belong to an unrelated run.
    if manual {
        if let Some(mut op) = runtime.manual_active.take() {
            op.cycle_id = Some(entry.cycle_id.clone());
            op.attempted = report.rooms.len();
            op.failed = rooms_failed;
            op.state = if report.collection_blocked {
                // A state failure stops before the probe updates driver detail.
                op.error = runtime
                    .collection_error
                    .clone()
                    .or_else(|| runtime.block_logged.clone())
                    .or_else(|| runtime.kakao_detail.clone());
                ManualState::Blocked
            } else if op.failed > 0 || op.attempted != op.selected || report.paused {
                op.error = report.rooms.iter().find_map(|room| room.error.clone());
                ManualState::Partial
            } else {
                ManualState::Completed
            };
            runtime.last_manual = Some(op);
        }
    }
    let rooms_truncated = report.rooms.iter().filter(|room| room.truncated).count();
    // A cycle that attempted no room says nothing about the rooms: the
    // summary stays the last collecting cycle's.
    if !report.rooms.is_empty() {
        runtime.last_cycle_summary = Some(CycleSummary::new(
            &entry,
            rooms_truncated,
            report.causes.clone(),
            report.files_deferred.clone(),
        ));
    }
    if !manual {
        if let Err(err) = cycle_record::record_night(state_dir, &entry, rooms_truncated) {
            state::log_line(
                state_dir,
                &format!("cannot add the cycle to the night history: {err}; the collection itself is unaffected; make sure the relay's state directory is readable, writable and has free space"),
            );
        }
    }
    if let Err(err) = cycle_record::publish(
        &config.sync_root(),
        state_dir,
        entry,
        &mut runtime.last_news_cycle,
    ) {
        state::log_line(
            state_dir,
            &format!(
                "cannot publish the cycle record: {err}; the collection itself is unaffected; make sure status/ under the sync root is readable, writable and has free space; the next cycle writes the record again"
            ),
        );
    }
}

fn mark_cycle_started(
    config: &Config,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
    kind: &'static str,
) {
    let sync_root_writable = state::sync_root_writable(&config.sync_root());
    let mut rt = runtime.write().unwrap();
    rt.schedule_timezone = config.time_zone().iana_name().map(str::to_owned);
    begin_cycle(&mut rt, kind);
    rt.sync_root_writable = Some(sync_root_writable);
}

fn begin_cycle(rt: &mut RuntimeInfo, kind: &'static str) {
    rt.last_cycle_started = Some(rt.now_string());
    rt.last_cycle_finished = None;
    rt.cycle_in_progress = true;
    rt.cycle_kind = Some(kind);
}

fn mark_cycle_finished(runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>) {
    let mut rt = runtime.write().unwrap();
    rt.cycle_in_progress = false;
    rt.last_cycle_finished = Some(rt.now_string());
}

fn refresh_runtime_now(
    config: &Config,
    state_dir: &Path,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
) {
    // Update only the schedule. Replacing an earlier read snapshot can
    // discard a manual request accepted while refreshing the daily claim.
    let snapshot = {
        let mut shared = runtime.write().unwrap();
        refresh_schedule_runtime(config, state_dir, &mut shared);
        shared.clone()
    };
    if let Err(err) = state::write_heartbeat(config, state_dir, &snapshot) {
        state::log_line(state_dir, &format!("cannot write heartbeat: {err}"));
    }
}

fn refresh_schedule_runtime(config: &Config, state_dir: &Path, runtime: &mut RuntimeInfo) {
    #[cfg(test)]
    if let Some(during_refresh) = DURING_SCHEDULE_REFRESH.take() {
        during_refresh();
    }
    let now = config.now();
    runtime.schedule_timezone = now.time_zone().iana_name().map(str::to_owned);
    runtime.schedule_mode = Some(config.schedule_mode().to_string());
    runtime.schedule_interval_seconds = config
        .schedule
        .is_none()
        .then_some(config.poll_interval_seconds);
    if let Some(minutes) = config.schedule_minutes() {
        let today = now.date();
        let claimed = state::claimed_date(state_dir, today);
        runtime.schedule_time = config.schedule.as_ref().map(|s| s.time.clone());
        runtime.last_claimed_kst_date = claimed.map(|d| d.to_string());
        runtime.schedule_due =
            claimed != Some(today) && now >= state::schedule_at(today, minutes, now.time_zone());
        runtime.next_run_at = Some(state::fmt_time(&state::next_schedule_at(
            &now, minutes, claimed,
        )));
        runtime.next_poll_at = None;
    } else {
        runtime.schedule_time = None;
        runtime.last_claimed_kst_date = None;
        runtime.schedule_due = false;
        runtime.next_run_at = None;
        // The scheduler owns the legacy deadline. Heartbeat must serialize it
        // unchanged so the UI countdown does not jump every 60 seconds.
    }
}

/// Independent liveness writer. It must not share the scheduler thread, since
/// driver automation and send operations can block for much longer than 60s.
fn heartbeat_loop(
    config_path: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    runtime: std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
) {
    loop {
        heartbeat_once(&config_path, &state_dir, &runtime);
        std::thread::sleep(std::time::Duration::from_secs(HEARTBEAT_INTERVAL_SECONDS));
    }
}

fn heartbeat_once(
    config_path: &Path,
    state_dir: &Path,
    runtime: &std::sync::Arc<std::sync::RwLock<RuntimeInfo>>,
) {
    if let Ok(config) = Config::load(config_path) {
        let _ = state::ensure_bus_dirs(&config.sync_root());
        let sync_root_writable = state::sync_root_writable(&config.sync_root());
        let mut candidate = runtime.read().unwrap().clone();
        candidate.sync_root_writable = Some(sync_root_writable);
        refresh_schedule_runtime(&config, state_dir, &mut candidate);
        let snapshot = {
            let mut shared = runtime.write().unwrap();
            shared.sync_root_writable = candidate.sync_root_writable;
            shared.schedule_mode = candidate.schedule_mode;
            shared.schedule_interval_seconds = candidate.schedule_interval_seconds;
            shared.schedule_time = candidate.schedule_time;
            shared.schedule_timezone = candidate.schedule_timezone;
            shared.last_claimed_kst_date = candidate.last_claimed_kst_date;
            shared.schedule_due = candidate.schedule_due;
            shared.next_run_at = candidate.next_run_at;
            shared.next_poll_at = candidate.next_poll_at;
            shared.clone()
        };
        if let Err(err) = state::write_heartbeat(&config, state_dir, &snapshot) {
            state::log_line(state_dir, &format!("cannot write heartbeat: {err}"));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `status` on the normal chat UI.
    const READY_STATUS: &str = r#"{"ok":true,"granted":true,"running":true,"launched":false,"main_window":true,"chat_ui":true,"logged_in":true,"locked":false,"snapshot":null}"#;

    #[test]
    fn blocked_guard_stops_reads_and_keeps_daily_run_retryable() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &["Work"]);
        let today = state::now_local().date();
        assert!(state::claim_daily_run(dir, today).unwrap());
        let mut runtime = RuntimeInfo {
            files_captured_last_cycle: 4,
            files_pass_ms_last_cycle: 500,
            open_scan_ms_last_cycle: 19000,
            stale_retries_last_cycle: 1,
            read_wait_ms_last_cycle: 750,
            read_not_ready_last_cycle: 1,
            ..Default::default()
        };
        let guard_calls = std::cell::Cell::new(0u32);
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| {
                guard_calls.set(guard_calls.get() + 1);
                Err("missing main KakaoTalk window".to_string())
            },
            true,
            &mut |_| {},
            None,
        );
        assert!(report.collection_blocked);
        assert!(report.rooms.is_empty());
        // A persistent failure blocks after exactly GUARD_ATTEMPTS tries, not
        // on the first one.
        assert_eq!(guard_calls.get(), GUARD_ATTEMPTS);
        // The probe ran; no room was opened.
        assert_eq!(
            driver_args(&driver),
            vec![format!(
                "status --snapshot-dir {}",
                dir.join("snapshots").display()
            )]
        );
        assert_eq!(runtime.kakao_ready, Some(false));
        assert_eq!(runtime.files_captured_last_cycle, 0);
        assert_eq!(runtime.files_pass_ms_last_cycle, 0);
        assert_eq!(runtime.open_scan_ms_last_cycle, 0);
        assert_eq!(runtime.stale_retries_last_cycle, 0);
        assert_eq!(runtime.read_wait_ms_last_cycle, 0);
        assert_eq!(runtime.read_not_ready_last_cycle, 0);
        assert!(runtime.last_cycle_finished.is_some());
        assert!(should_unclaim_interrupted_daily(&config, &report, dir));
        state::unclaim_daily_run(dir, today);
        assert!(!state::is_daily_claimed(dir, today));

        // Recovery on the next attempt actually reaches the read path.
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            true,
            &mut |_| {},
            None,
        );
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert!(report.rooms[0].error.is_none());
        assert_eq!(runtime.kakao_ready, Some(true));
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));

        // A main window lost between initial readiness and the first room
        // must also block, without executing another room read.
        let before = driver_args(&driver).len();
        let mut calls = 0;
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| {
                calls += 1;
                if calls == 1 {
                    Ok(false)
                } else {
                    Err("main window disappeared".to_string())
                }
            },
            true,
            &mut |_| {},
            None,
        );
        assert!(report.collection_blocked);
        assert!(report.rooms.is_empty());
        // One more probe and the cycle-start chats pass, but no room read:
        // the per-room guard blocked the cycle before any `open`.
        let args = driver_args(&driver);
        assert_eq!(args.len(), before + 2, "{args:?}");
        assert!(args[before].starts_with("status --snapshot-dir"));
        assert_eq!(args[before + 1], "chats --limit 500");
    }

    #[test]
    fn unconfirmed_tab_blocks_the_cycle_without_repressing_or_opening_a_room() {
        struct NoUi;
        impl crate::kakao_window::ScriptRunner for NoUi {
            fn run_osascript(&self, _: &str) -> Result<String, String> {
                Ok("0".into())
            }
        }
        for (reply, reason) in [
            (r#"{"tab":"open_chat"}"#, "OpenChat is selected"),
            (r#"{"tab":"unknown"}"#, "version may not be supported"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &["Sample Club"]);
            std::fs::write(driver.with_extension("tab"), reply).unwrap();
            let mut runtime = RuntimeInfo::default();
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                crate::kakao_window::chats_tab_guard(&client, &NoUi),
                true,
                &mut |_| {},
                None,
            );
            assert!(report.collection_blocked && report.rooms.is_empty());
            assert!(runtime.block_logged.as_deref().unwrap().contains(reason));
            let calls = driver_args(&driver);
            assert!(calls[0].starts_with("status "));
            assert_eq!(&calls[1..], ["tab", "tab"]);
        }
    }

    #[test]
    fn transient_tab_failures_retry_reads_without_extra_input() {
        use std::cell::Cell;
        #[derive(Default)]
        struct CountPresses(Cell<usize>);
        impl crate::kakao_window::ScriptRunner for CountPresses {
            fn run_osascript(&self, script: &str) -> Result<String, String> {
                if script.contains("chatrooms") {
                    self.0.set(self.0.get() + 1);
                }
                Ok("0".into())
            }
        }

        let chats = r#"{"tab":"chats"}"#;
        let other = r#"{"tab":"other"}"#;
        let failed = r#"{"error":"private inspection detail"}"#;
        for (replies, expected_presses, blocked) in [
            (vec![failed, chats, chats], 0, false),
            (vec![chats, failed, failed, chats], 0, false),
            (vec![other, failed, chats, chats], 1, false),
            (vec![failed, failed, failed], 0, true),
            (vec![other, failed, failed, failed], 1, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &["Sample Club"]);
            std::fs::write(driver.with_extension("tab.seq"), replies.join("\n") + "\n").unwrap();
            let mut runtime = RuntimeInfo::default();
            let runner = CountPresses::default();
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                crate::kakao_window::chats_tab_guard(&client, &runner),
                true,
                &mut |_| {},
                None,
            );
            let calls = driver_args(&driver);
            assert_eq!(runner.0.get(), expected_presses, "{calls:?}");
            assert_eq!(
                calls.iter().filter(|s| *s == "tab").count(),
                replies.len(),
                "{calls:?}"
            );
            assert_eq!(report.collection_blocked, blocked, "{calls:?}");
            assert_eq!(opens_of(&driver, "Sample Club"), usize::from(!blocked));
            if blocked {
                let reason = runtime.block_logged.as_deref().unwrap();
                assert!(reason.contains("driver"), "{reason}");
                assert!(!reason.contains("private"), "{reason}");
            }
        }
    }

    #[test]
    fn guard_recovers_after_transient_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = native_rig(dir, &["Work"]);
        let mut runtime = RuntimeInfo::default();
        // Fails its first two calls (both the cycle-start check and, on
        // retry, the ones after it), then recovers.
        let guard_calls = std::cell::Cell::new(0u32);
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| {
                guard_calls.set(guard_calls.get() + 1);
                if guard_calls.get() <= 2 {
                    Err("transient stall".to_string())
                } else {
                    Ok(false)
                }
            },
            true,
            &mut |_| {},
            None,
        );
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert!(report.rooms[0].error.is_none());
        // 2 failures + 1 success to clear the cycle-start guard, plus 1 more
        // successful call for the per-room guard: 4 total, never blocked.
        assert_eq!(guard_calls.get(), 4);
    }

    /// One file row whose `Save` drops the file into `downloads`.
    struct OneFileUi {
        downloads: std::path::PathBuf,
    }

    impl RoomFileUi for OneFileUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            Ok(())
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<files::RowSnapshot>, String> {
            Ok(vec![files::RowSnapshot {
                index: 0,
                native_sender: None,
                save_error: None,
                texts: ["박마루", "회의자료_초안.pdf", "Size: 1.0KB", "오후 3:13"]
                    .map(String::from)
                    .to_vec(),
                has_save: true,
            }])
        }

        fn press_save(
            &self,
            _room: &str,
            _file: &files::FileRow,
        ) -> Result<files::PressReply, String> {
            std::fs::write(self.downloads.join("회의자료_초안.pdf"), [b'x'; 1024])
                .map(|_| files::PressReply::default())
                .map_err(|err| err.to_string())
        }

        fn close_window(&self, _room: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// One cycle over the file-and-link fixture, whose file row `OneFileUi`
    /// saves. `seed_ring` records the file message's id in the dedupe ring as
    /// an earlier cycle would have; `prepare` then gets the bus root and that
    /// message's envelope as this cycle builds it. Returns the room's counts,
    /// the manifest line and the envelope id.
    fn file_cycle(
        seed_ring: bool,
        prepare: impl FnOnce(&Path, &kakao::Envelope),
    ) -> (RoomCycleCount, serde_json::Value, String) {
        file_cycle_with_check(seed_ring, prepare, |_, _, _| {})
    }

    fn file_cycle_with_check(
        seed_ring: bool,
        prepare: impl FnOnce(&Path, &kakao::Envelope),
        check: impl FnOnce(&Path, Config, &KakaoClient),
    ) -> (RoomCycleCount, serde_json::Value, String) {
        use std::os::unix::fs::PermissionsExt;
        const DUMP: &str = include_str!("../fixtures/native/file-and-link.json");
        const CHAT: &str = "샘플 자료방";
        let tmp = tempfile::tempdir().unwrap();
        let dump_path = tmp.path().join("dump.json");
        std::fs::write(&dump_path, DUMP).unwrap();
        let driver = tmp.path().join("agent-kakao-driver");
        std::fs::write(
            &driver,
            format!(
                "#!/bin/sh\n[ \"$1\" = status ] && echo '{READY_STATUS}'\n[ \"$1\" = read ] && cat '{}'\nexit 0\n",
                dump_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = KakaoClient::new(driver);
        let downloads = tmp.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let bus = tmp.path().join("bus");
        std::fs::create_dir_all(&bus).unwrap();
        let config = Config {
            timezone: Some(jiff::tz::TimeZone::get("Asia/Seoul").unwrap()),
            sync_root: bus.display().to_string(),
            chats: vec![crate::config::ChatConfig {
                name: CHAT.to_string(),
                enabled: true,
                files_allowed: true,
                ..Default::default()
            }],
            files: crate::config::FilesConfig {
                enabled: true,
                download_dir: Some(downloads.display().to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        // The file message's envelope, as this cycle builds it.
        let read = crate::native::extract_messages(&crate::native::parse_dump(DUMP).unwrap(), 30);
        let file_message = &read.messages[0];
        assert_eq!(file_message.attachment_names, ["회의자료_초안.pdf"]);
        let envelope = kakao::build_envelope(
            CHAT,
            &build_slug_map(&config, &bus).unwrap()[CHAT],
            file_message,
            &jiff::Timestamp::now().to_zoned_datetime(state::kst()),
            1,
            kakao::ENGINE_NATIVE,
        );
        if seed_ring {
            let mut dedupe = DedupeStore::default();
            dedupe.record(CHAT, envelope.message.id.trim_start_matches("sha256:"));
            dedupe.save(tmp.path()).unwrap();
        }
        prepare(&bus, &envelope);

        let mut report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            tmp.path(),
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: downloads.clone(),
            })),
        );

        let room = report.rooms.remove(0);
        let manifest = std::fs::read_to_string(bus.join("media/captured.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(manifest.trim()).unwrap();
        assert_eq!(line["name"], "회의자료_초안.pdf");
        check(tmp.path(), config, &client);
        (room, line, envelope.message.id)
    }

    #[test]
    fn a_complete_save_pass_settles_only_permitted_export_attachments() {
        let (room, line, id) = file_cycle_with_check(
            false,
            |bus, envelope| {
                let message = &envelope.message;
                let dir = bus.join("messages").join(&message.room_slug);
                std::fs::create_dir_all(&dir).unwrap();
                let mut data = String::new();
                for (id, name, count) in [
                    (
                        message.id.as_str(),
                        message.attachments[0].name.as_deref(),
                        1,
                    ),
                    ("other", Some("other-z.pdf"), 1),
                    ("group", None, 3),
                ] {
                    let item = serde_json::json!({"message_id":id, "sent_at": message.sent_at,
                    "name": name, "count": count, "status": "pending"});
                    data.push_str(&format!("{item}\n"));
                }
                std::fs::write(dir.join("attachments.jsonl"), data).unwrap();
            },
            |_, config, _| {
                let bus = config.sync_root();
                let slug = &build_slug_map(&config, &bus).unwrap()[&config.chats[0].name];
                let text = std::fs::read_to_string(
                    bus.join("messages").join(slug).join("attachments.jsonl"),
                )
                .unwrap();
                for line in text.lines() {
                    let item: serde_json::Value = serde_json::from_str(line).unwrap();
                    let expected = match item["message_id"].as_str().unwrap() {
                        "other" => "unavailable",
                        "group" => "pending",
                        _ => "linked",
                    };
                    assert_eq!(item["status"], expected);
                }
                assert_eq!(text.lines().count(), 3);
            },
        );
        assert_eq!(room.files, 1);
        assert_eq!(line["message_id"], id);
    }

    /// A file whose message is filed in this same pass links to
    /// that envelope.
    #[test]
    fn a_file_links_to_the_envelope_written_in_the_same_pass() {
        let (room, line, id) = file_cycle(false, |_, _| {});

        assert!(room.error.is_none(), "{:?}", room.error);
        assert_eq!((room.read, room.new, room.files), (3, 3, 1));
        assert_eq!(line["message_id"], id.as_str());
    }

    /// The file message was filed on an earlier cycle, so the
    /// dedupe ring skips it on this one, and the file saved now still links
    /// to that envelope, which is at its bus path.
    #[test]
    fn a_file_whose_message_the_dedupe_ring_skips_still_links() {
        let (room, line, id) = file_cycle(true, |bus, envelope| {
            write_envelope(bus, envelope).unwrap();
        });

        assert!(room.error.is_none(), "{:?}", room.error);
        // Three messages read, the file message skipped by the ring.
        assert_eq!((room.read, room.new, room.files), (3, 2, 1));
        assert_eq!(line["message_id"], id.as_str());
    }

    /// A ring-skipped message whose envelope is not on the bus is no
    /// link target, so no `message_id` points at a missing envelope.
    #[test]
    fn a_ring_skipped_message_with_no_envelope_on_the_bus_does_not_link() {
        let (room, line, _) = file_cycle(true, |_, _| {});

        assert!(room.error.is_none(), "{:?}", room.error);
        assert_eq!((room.read, room.new, room.files), (3, 2, 1));
        assert!(line.get("message_id").is_none(), "{line}");
    }

    #[test]
    fn deferred_resume_indexes_visible_files_without_writing_messages() {
        for duplicate in [false, true] {
            let (room, line, id) = file_cycle_with_check(
                true,
                |bus, envelope| {
                    let dir = bus.parent().unwrap();
                    let path = dir.join("dump.json");
                    let mut dump: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    dump["ready"] = false.into();
                    let rows = dump["rows"].as_array_mut().unwrap();
                    rows[0]["items"][0]["help"] = "9/11/26".into();
                    if duplicate {
                        let mut second = rows[0].clone();
                        second["index"] = 3.into();
                        rows.push(second);
                    }
                    let data = dump.to_string();
                    std::fs::write(path, &data).unwrap();
                    // The dated row has only its pre-upgrade envelope on disk.
                    let mut legacy = envelope.clone();
                    legacy.message.sent_at = "2026-09-11T15:13:00+09:00".into();
                    write_envelope(bus, &legacy).unwrap();
                    let mut store = DedupeStore::load(dir).unwrap();
                    let chat = &envelope.message.chat;
                    store.observe_high_water(chat, &legacy.message.sent_at);
                    let read = crate::native::extract_messages(
                        &crate::native::parse_dump(&data).unwrap(),
                        30,
                    );
                    let plan = filing::filing_plan(
                        &read.messages,
                        30,
                        chat,
                        &legacy.message.room_slug,
                        &jiff::Timestamp::now().to_zoned_datetime(state::kst()),
                        kakao::ENGINE_NATIVE,
                        &mut store,
                    );
                    plan[1].failed(&mut store, chat);
                    assert!(store.resume.contains_key(chat));
                    store.save(dir).unwrap();
                    std::fs::copy(dir.join("dedupe.json"), dir.join("before.json")).unwrap();
                },
                |dir, mut config, client| {
                    let state = |name| {
                        serde_json::from_slice::<serde_json::Value>(
                            &std::fs::read(dir.join(name)).unwrap(),
                        )
                        .unwrap()
                    };
                    assert_eq!(state("before.json"), state("dedupe.json"));
                    assert_eq!(RoomsFailing::load(dir), RoomsFailing::default());
                    if !duplicate {
                        let mut full = state("dump.json");
                        full["ready"] = true.into();
                        std::fs::write(dir.join("dump.json"), full.to_string()).unwrap();
                        config.files.enabled = false;
                        assert_eq!(retry_cycle(dir, &config, client).new, 2);
                        assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
                        assert_eq!(retry_cycle(dir, &config, client).new, 0);
                    }
                },
            );
            assert!(room.error.is_none(), "{:?}", room.error);
            assert_eq!((room.read_not_ready, room.new, room.files), (1, 0, 1));
            if duplicate {
                assert!(line.get("message_id").is_none());
            } else {
                assert_eq!(line["message_id"], id);
            }
        }
    }

    #[test]
    fn later_file_keeps_its_existing_link_after_an_earlier_write_fails() {
        for legacy in [true, false] {
            let mut expected = String::new();
            let (room, line, _) = file_cycle(true, |bus, envelope| {
                let path = bus.parent().unwrap().join("dump.json");
                let mut dump: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                let rows = dump["rows"].as_array_mut().unwrap();
                rows[0]["items"][0]["help"] = "9/11/26".into();
                let mut earlier = rows.remove(1);
                earlier["items"][0]["help"] = "9/10/26".into();
                rows.insert(0, earlier);
                let data = dump.to_string();
                std::fs::write(path, &data).unwrap();
                let read =
                    crate::native::extract_messages(&crate::native::parse_dump(&data).unwrap(), 30);
                let msg = &envelope.message;
                let mut existing = kakao::build_envelope(
                    &msg.chat,
                    &msg.room_slug,
                    &read.messages[1],
                    &jiff::Timestamp::now().to_zoned_datetime(state::kst()),
                    1,
                    kakao::ENGINE_NATIVE,
                );
                assert!(!existing.message.sent_at_estimated);
                if legacy {
                    existing.message.id.clone_from(&msg.id);
                }
                write_envelope(bus, &existing).unwrap();
                expected = existing.message.id;
                std::fs::write(
                    bus.join("messages").join(&msg.room_slug).join("2026-09-10"),
                    b"",
                )
                .unwrap();
            });
            assert!(room.error.as_deref().unwrap().contains("cannot create"));
            assert_eq!((room.read, room.new, room.files), (3, 0, 1));
            assert_eq!(line["message_id"], expected);
        }
    }

    /// A message whose envelope write fails is no link target.
    #[test]
    fn a_message_whose_envelope_write_fails_does_not_link() {
        // A file where `messages/` should be: every envelope write fails.
        let (room, line, _) = file_cycle(false, |bus, _| {
            std::fs::write(bus.join("messages"), b"").unwrap();
        });

        assert!(room
            .error
            .as_deref()
            .unwrap()
            .contains("cannot verify existing message"));
        assert_eq!((room.read, room.new, room.files), (3, 0, 1));
        assert!(line.get("message_id").is_none(), "{line}");
    }

    // -----------------------------------------------------------------
    // Per-room failure accounting, strategy logging, block backoff

    /// A driver-only client with its stand-ins in `dir`. The driver's `open`
    /// prints `<driver>.open.<room>` when that file exists (exit 1 when it is
    /// an error), else a `list_select` success; its `status` likewise prints
    /// `<driver>.status`, else `READY_STATUS`; its `read` prints
    /// `<driver>.read.<room>.once` once (then removes it), else
    /// `<driver>.read.<room>` when that file exists, else the one-to-one
    /// fixture retitled to the room; its `rows` prints `<driver>.rows`
    /// when present; its `chats` prints
    /// `<driver>.chats.<n>` on its n-th call when that file exists, else
    /// `<driver>.chats` (exit 1 when it is an error), seeded with each room
    /// once; its `expand` prints the next line of `<driver>.expand.seq`
    /// (exit 1 when it is an error), else an error. Tests write and remove
    /// the reply files between cycles.
    fn native_rig(dir: &Path, rooms: &[&str]) -> (Config, KakaoClient, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dump = dir.join("dump.json");
        std::fs::write(&dump, include_str!("../fixtures/native/one-to-one-en.json")).unwrap();
        let driver = dir.join("agent-kakao-driver");
        std::fs::write(
            &driver,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  tab)
    reply="$0.tab"
    if [ -s "$reply.seq" ]; then
      line=$(head -n 1 "$reply.seq")
      tail -n +2 "$reply.seq" > "$reply.seq.t"; mv "$reply.seq.t" "$reply.seq"
      printf '%s\n' "$line"; case "$line" in *'"error"'*) exit 1 ;; esac
    else cat "$reply"; fi ;;
  probe)
    reply="$0.probe"
    if [ "$2" = "--activate" ]; then reply="$0.activate"; fi
    [ -f "$reply.pause" ] && : > "$(dirname "$0")/paused"
    [ -f "$reply.rename" ] && : > "$(dirname "$0")/room-rename.json"
    cat "$reply" ;;
  status)
    reply="$0.status"
    if [ -f "$reply" ]; then cat "$reply"; grep -q '"error"' "$reply" && exit 1; exit 0; fi
    printf '%s\n' '{READY_STATUS}' ;;
  open)
    case "$2" in */*) echo '{{"window":72}}'; exit 0 ;; esac
    reply="$0.open.$2"
    if [ -s "$reply.seq" ]; then
      line=$(head -n 1 "$reply.seq"); tail -n +2 "$reply.seq" > "$reply.seq.t"; mv "$reply.seq.t" "$reply.seq"
      [ -f "$reply.pause" ] && : > "$(dirname "$0")/paused"
      printf '%s\n' "$line"; case "$line" in *'"error"'*) exit 1 ;; esac; exit 0
    fi
    if [ -f "$reply" ]; then cat "$reply"; grep -q '"error"' "$reply" && exit 1; exit 0; fi
    kind=""; [ "$3" = "--kind" ] && kind=",\"kind\":\"$4\""
    printf '{{"ok":true,"title":"%s","opened":true,"strategy":"list_select","tried":["existing","list_select"]%s}}\n' "$2" "$kind" ;;
  read)
    reply="$0.read.$2"
    if [ -f "$reply.once" ]; then cat "$reply.once"; rm "$reply.once"
    elif [ -f "$reply" ]; then cat "$reply"
    else sed "s/Sample Buddy/$2/g" '{}'; fi ;;
  rows)
    if [ -f "$0.rows" ]; then cat "$0.rows"; fi ;;
  chats)
    n=$(( $(cat "$0.chats.n" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$0.chats.n"
    reply="$0.chats.$n"; [ -f "$reply" ] || reply="$0.chats"
    cat "$reply"; grep -q '"error"' "$reply" && exit 1; exit 0 ;;
  download-photo)
    if [ -f "$0.png" ]; then
      cat "$0.png" > "$(dirname "$0")/downloads/fixture-$3.png" || exit 1
      echo '{{"ok":true,"menu_closed":true}}'
      exit 0
    fi
    cat "$0.photo"; exit 1 ;;
  export-check)
    if [ -f "$0.export-check.once" ]; then cat "$0.export-check.once"; rm "$0.export-check.once"
    elif [ -f "$0.export-check" ]; then cat "$0.export-check"
    else echo '{{"clear":true}}'; fi ;;
  export-text)
    exec python3 -I "$0.export" "$@" ;;
  expand)
    line=$(head -n 1 "$0.expand.seq" 2>/dev/null); tail -n +2 "$0.expand.seq" > "$0.expand.seq.t" 2>/dev/null; mv "$0.expand.seq.t" "$0.expand.seq" 2>/dev/null
    [ -n "$line" ] || line='{{"error":"no expand reply set"}}'
    printf '%s\n' "$line"; case "$line" in *'"error"'*) exit 1 ;; esac; exit 0 ;;
esac
"#,
                dump.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rows: Vec<(&str, &str)> = rooms.iter().map(|room| (*room, "Sep 15")).collect();
        set_chats(&driver, &rows);
        let bus = dir.join("bus");
        state::ensure_bus_dirs(&bus).unwrap();
        let config = Config {
            sync_root: bus.display().to_string(),
            chats: rooms
                .iter()
                .map(|name| crate::config::ChatConfig {
                    name: name.to_string(),
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let client = KakaoClient::new(driver.clone());
        (config, client, driver)
    }

    /// The driver's `chats` dump: rows of (title, the label after it); a
    /// digits-only label makes a group row.
    fn set_chats(driver: &Path, rows: &[(&str, &str)]) {
        set_chats_reply(driver, "chats", rows);
    }

    /// `set_chats` for one file: `chats` (every call) or `chats.<n>`.
    fn set_chats_reply(driver: &Path, file: &str, rows: &[(&str, &str)]) {
        let rows: Vec<serde_json::Value> = rows
            .iter()
            .enumerate()
            .map(|(index, (title, label))| {
                serde_json::json!({"index": index, "items": [
                    {"role": "AXStaticText", "value": title},
                    {"role": "AXStaticText", "value": label},
                ]})
            })
            .collect();
        let dump = serde_json::json!({ "rows": rows }).to_string();
        std::fs::write(format!("{}.{file}", driver.display()), dump).unwrap();
    }

    fn set_open_reply(driver: &Path, room: &str, reply: Option<&str>) {
        let path = std::path::PathBuf::from(format!("{}.open.{room}", driver.display()));
        match reply {
            Some(reply) => std::fs::write(path, reply).unwrap(),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// `open <room>` replies, one per call, before the usual one.
    fn set_open_seq(driver: &Path, room: &str, replies: &[&str]) {
        let lines: String = replies.iter().map(|reply| format!("{reply}\n")).collect();
        std::fs::write(format!("{}.open.{room}.seq", driver.display()), lines).unwrap();
    }

    /// One cycle over `names` (every managed room when empty), files off.
    fn native_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        names: &[&str],
    ) -> CycleReport {
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let rooms = select_rooms(config, &names).unwrap();
        poll_once_with_guard(
            config,
            &rooms,
            client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        )
    }

    // Advance only once the fake driver reads the target room. Sampling at
    // cycle start, or before the room's final read, still sees the old time.
    fn timed_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        driver: &Path,
        start: &str,
        end: &str,
    ) -> CycleReport {
        // native_rig consumes the one-shot reply during the read.
        let reply = format!("{}.read.{PAL}", driver.display());
        let once = format!("{reply}.once");
        std::fs::copy(reply, &once).unwrap();
        let before = state::parse_rfc3339(start).unwrap();
        let after = state::parse_rfc3339(end).unwrap();
        TEST_READ_CLOCK.set(Some(Box::new(move || {
            if Path::new(&once).exists() {
                before
            } else {
                after
            }
            .to_zoned_datetime(state::kst())
        })));
        let report = native_cycle(dir, config, client, &[]);
        TEST_READ_CLOCK.set(None);
        report
    }

    #[test]
    fn undated_message_uses_the_room_read_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL]);
        let dated = read_dump(BUDDY, &[("Ari", "first", "09:50", Some("2026-09-02"))]);
        let undated = read_dump(PAL, &[("Ari", "between rooms", "10:02", None)]);
        std::fs::write(format!("{}.read.{BUDDY}", driver.display()), &dated).unwrap();
        std::fs::write(format!("{}.read.{PAL}", driver.display()), &undated).unwrap();
        let mut store = DedupeStore::default();
        store.observe_high_water(PAL, "2026-09-02T09:55:00+09:00");
        store.save(dir).unwrap();

        let start = "2026-09-02T10:00:00+09:00";
        let end = "2026-09-02T10:05:00+09:00";
        let report = timed_cycle(dir, &config, &client, &driver, start, end);
        assert_eq!(report.rooms[1].new, 1);
        assert_eq!(
            filed(&config, "sent_at"),
            ["2026-09-02T09:50:00+09:00", "2026-09-02T10:02:00+09:00"]
        );
        assert_eq!(
            DedupeStore::load(dir).unwrap().high_water[PAL],
            "2026-09-02T10:02:00+09:00"
        );

        // Compare the dated ID with the old cycle-start calculation and
        // verify both files at their expected paths before and after replay.
        let root = config.sync_root();
        let saved = |room: &RoomCycleCount, dump: &str, reference: &str| {
            let read = crate::native::extract_messages(
                &crate::native::parse_dump(dump).unwrap(),
                config.read_limit,
            );
            let expected = kakao::build_envelope(
                &room.chat,
                &room.slug,
                &read.messages[0],
                &state::parse_rfc3339(reference)
                    .unwrap()
                    .to_zoned_datetime(state::kst()),
                1,
                kakao::ENGINE_NATIVE,
            );
            let path = envelope_path(&root, &expected);
            let bytes = std::fs::read(&path).unwrap();
            let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(stored["message"]["id"], expected.message.id);
            assert_eq!(stored["message"]["sent_at_estimated"], room.chat == PAL);
            (path, bytes)
        };
        let originals = [
            saved(&report.rooms[0], &dated, start),
            saved(&report.rooms[1], &undated, end),
        ];
        let replay = timed_cycle(
            dir,
            &config,
            &client,
            &driver,
            "2026-09-03T10:00:00+09:00",
            "2026-09-03T10:05:00+09:00",
        );
        assert_eq!(replay.new_messages, 0);
        for (path, bytes) in originals {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn undated_messages_straddle_midnight_in_one_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[PAL]);
        set_open_seq(&driver, PAL, &[NOT_FRONTMOST]);
        std::fs::write(
            format!("{}.read.{PAL}", driver.display()),
            read_dump(
                PAL,
                &[
                    ("Ari", "before midnight", "23:59", None),
                    ("Ari", "after midnight", "00:02", None),
                ],
            ),
        )
        .unwrap();
        let report = timed_cycle(
            dir,
            &config,
            &client,
            &driver,
            "2026-09-02T23:58:00+09:00",
            "2026-09-03T00:03:00+09:00",
        );
        assert_eq!(opens_of(&driver, PAL), 2);
        assert_eq!(report.new_messages, 2);
        assert_eq!(
            filed(&config, "sent_at"),
            ["2026-09-02T23:59:00+09:00", "2026-09-03T00:02:00+09:00"]
        );
    }

    #[test]
    fn nfd_config_collects_only_the_equivalent_driver_title() {
        use unicode_normalization::UnicodeNormalization;

        let nfc = "가든 모임";
        let nfd: String = nfc.nfd().collect();
        assert_ne!(nfc, nfd);
        for opened in [nfc, "다른 모임"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &[&nfd]);
            set_chats(&driver, &[(nfc, "Sep 15")]);
            let dump = read_dump(opened, &[("Robin", "Green", "09:00", Some("2026-09-01"))]);
            std::fs::write(format!("{}.read.{nfd}", driver.display()), dump).unwrap();
            let report = native_cycle(dir, &config, &client, &[]);

            let room = &report.rooms[0];
            assert_eq!(room.chat, nfd);
            if opened == nfc {
                assert!(room.error.is_none(), "{:?}", room.error);
                assert_eq!(report.new_messages, 1);
                assert_eq!(filed(&config, "chat"), [nfd.as_str()]);
            } else {
                assert!(room.error.as_deref().unwrap().contains("instead of"));
                assert_eq!(report.new_messages, 0);
                assert!(filed(&config, "chat").is_empty());
            }
        }
    }

    #[test]
    fn normalization_only_scan_collision_is_not_read() {
        use unicode_normalization::UnicodeNormalization;

        let nfc = "가든 모임";
        let nfd: String = nfc.nfd().collect();
        let tmp = tempfile::tempdir().unwrap();
        let (config, client, driver) = native_rig(tmp.path(), &[nfc]);
        set_chats(&driver, &[(&nfd, "Sep 15"), (nfc, "Sep 14")]);
        let report = native_cycle(tmp.path(), &config, &client, &[]);
        assert!(report.rooms[0]
            .error
            .as_deref()
            .unwrap()
            .contains("ambiguous"));
        assert!(opens_and_reads(&driver).is_empty());
    }

    #[test]
    fn native_read_logs_only_the_notice_count() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let fixture = include_str!("../tests/fixtures/centred-notices.json");
        let room = crate::native::parse_dump(fixture).unwrap().chat;
        let (config, client, driver) = native_rig(dir, &[&room]);
        std::fs::write(format!("{}.read.{room}", driver.display()), fixture).unwrap();
        let report = native_cycle(dir, &config, &client, &[]);
        assert_eq!(report.new_messages, 3);
        assert_eq!(log_count(dir, "native read: notices_omitted=2"), 1);
        assert_eq!(log_count(dir, "Riley"), 0);
    }

    #[test]
    fn disabled_file_backend_skips_save_and_file_window_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (mut config, client, driver) = native_rig(dir, &["Work"]);
        config.chats[0].files_allowed = true;
        config.files.enabled = true;
        config.files.helper = "system-events".into();
        config.files.download_dir = Some(dir.display().to_string());
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            None,
        );
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(report.files_captured, 0);
        let args = driver_args(&driver);
        assert!(
            args.iter().any(|line| line.starts_with("read Work")),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|line| line.starts_with("rows ")
                || line.starts_with("press-save ")
                || line.starts_with("close ")),
            "{args:?}"
        );
        // The native reader gets no --keep-window request for the skipped pass.
        assert!(
            !args.iter().any(|line| line.contains("--keep-window")),
            "{args:?}"
        );
    }

    #[test]
    fn unreadable_registry_blocks_filing_until_reverse_assignments_are_restored() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (config, client, driver) = native_rig(dir, &["Lab One", "Lab-One"]);
        let bus = config.sync_root();
        let path = bus.join("rooms/rooms.json");
        let settings = dir.join("config.yaml");
        config.save(&settings).unwrap();
        let before = fs::read(&settings).unwrap();
        let valid = serde_json::to_vec(&serde_json::json!({"updated_at":"x","rooms":[
            {"name":"Lab-One","slug":"lab-one","managed":true,"send_allowed":false,"priority":"medium"},
            {"name":"Lab One","slug":"lab-one-old","managed":true,"send_allowed":false,"priority":"medium"}
        ]})).unwrap();
        fs::write(&path, &valid).unwrap();
        let original = build_slug_map(&config, &bus).unwrap();
        assert_eq!(original["Lab-One"], "lab-one");
        assert_eq!(original["Lab One"], "lab-one-old");
        let check_blocked = || {
            let report = native_cycle(dir, &config, &client, &[]);
            assert!(report.collection_blocked && report.rooms.is_empty());
            assert!(build_slug_map(&config, &bus)
                .unwrap_err()
                .contains("rooms/rooms.json"));
            assert!(!driver.with_extension("args").exists());
            assert_eq!(fs::read_dir(bus.join("messages")).unwrap().count(), 0);
            assert_eq!(fs::read(&settings).unwrap(), before);
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&path).is_err() {
            check_blocked();
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), valid);
        // A non-file also fails for privileged test runners.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        check_blocked();
        fs::remove_dir(&path).unwrap();
        fs::write(&path, b"{").unwrap();
        check_blocked();
        assert_eq!(fs::read(&path).unwrap(), b"{");
        fs::write(&path, valid).unwrap();
        let reloaded = Config::load(&settings).unwrap();
        let report = native_cycle(dir, &reloaded, &client, &[]);
        assert!(!report.collection_blocked && report.new_messages > 0);
        assert_eq!(build_slug_map(&reloaded, &bus).unwrap(), original);
        for slug in original.values() {
            assert!(bus.join("messages").join(slug).is_dir());
        }
    }

    #[test]
    fn a_registry_change_during_the_window_guard_cannot_redirect_a_read() {
        for missing in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let (config, client, driver) = native_rig(dir, &["Lab One"]);
            let bus = config.sync_root();
            let path = bus.join("rooms/rooms.json");
            crate::rooms::write_rooms_file(&bus, &crate::rooms::rooms_file(vec![], 0, 0)).unwrap();
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut RuntimeInfo::default(),
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| {
                    if missing {
                        std::fs::remove_file(&path).unwrap()
                    } else {
                        std::fs::write(&path, b"{").unwrap()
                    }
                    Ok(false)
                },
                false,
                &mut |_| {},
                Some(Box::new(OneFileUi {
                    downloads: dir.to_path_buf(),
                })),
            );
            assert!(report.collection_blocked && report.rooms.is_empty());
            assert!(opens_and_reads(&driver).is_empty());
            assert_eq!(std::fs::read(&path).ok(), (!missing).then(|| b"{".to_vec()));
        }
    }

    #[test]
    fn published_invalid_slug_falls_back_in_the_envelope_slug_map() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            chats: vec![ChatConfig {
                name: "Work".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let raw = serde_json::to_vec(&serde_json::json!({
            "updated_at": "x", "rooms": [{"name": "Work", "slug": "../../outside", "managed": true, "send_allowed": false, "priority": "medium"}]
        })).unwrap();
        crate::atomic_file::write_atomic(&temp.path().join("rooms/rooms.json"), &raw).unwrap();
        let map = build_slug_map(&config, temp.path()).unwrap();
        assert_eq!(map["Work"], "work");
        assert!(temp
            .path()
            .join("messages")
            .join(&map["Work"])
            .starts_with(temp.path().join("messages")));
    }

    fn heartbeat_failing(config: &Config, dir: &Path) -> serde_json::Value {
        state::write_heartbeat(config, dir, &RuntimeInfo::default()).unwrap();
        let raw = std::fs::read_to_string(config.sync_root().join("status/relay.json")).unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["rooms_failing"].clone()
    }

    fn log_count(dir: &Path, needle: &str) -> usize {
        std::fs::read_to_string(dir.join("relay.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(needle))
            .count()
    }

    fn driver_args(driver: &Path) -> Vec<String> {
        std::fs::read_to_string(format!("{}.args", driver.display()))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn disabled_file_backend_preserves_existing_protected_room_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = dialog_rig(dir, &[BUDDY, "Sample Pal"]);
        config.files.helper = "system-events".into();
        await_confirmation(dir, BUDDY);
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |close_strays| {
                assert!(!close_strays);
                Ok(false)
            },
            false,
            &mut |_| {},
            None,
        );
        assert!(!report.collection_blocked);
        let args = driver_args(&dir.join("agent-kakao-driver"));
        let buddy_read = args
            .iter()
            .find(|line| line.starts_with("read Sample Buddy "))
            .unwrap();
        assert!(buddy_read.contains("--keep-window"), "{args:?}");
        assert!(!args
            .iter()
            .any(|line| line.starts_with("close ") || line.starts_with("press-save ")));
        assert!(files::FileRing::load(dir).has_awaiting());
    }

    fn export_rig(dir: &Path, mode: &str) -> (Config, KakaoClient, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
        let folder = dir.join("private exports");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        config.collect.expand_long = false;
        config.kakao.own_name = Some("Synthetic Own".into());
        config.export.enabled = true;
        config.export.folder = Some(folder.canonicalize().unwrap().display().to_string());
        let scan = client.chats_native_at(config.now().date()).unwrap();
        let entries = crate::rooms::merge(&scan, &config, None);
        config.chats[0].export_allowed = true;
        crate::rooms::write_rooms_file(
            &config.sync_root(),
            &crate::rooms::rooms_file(entries, 0, 1),
        )
        .unwrap();
        set_open_reply(&driver, BUDDY, Some(r#"{"window":72}"#));
        std::fs::write(driver.with_extension("mode"), mode).unwrap();
        std::fs::write(driver.with_extension("export"), r#"import json, sys
from pathlib import Path
script, command, title, flag, folder, pin, number = sys.argv
assert (command, flag, pin, number) == ("export-text", "--folder", "--window", "72")
mode = Path(script).with_suffix(".mode").read_text()
if mode.startswith(("reply:", "fail:", "nonzero:")):
    kind, response = mode.split(":", 1)
    print(json.dumps({"error": response}) if kind == "fail" else response)
    sys.exit(0 if kind == "reply" else 1)
if mode in ("outdated", "uncertain"):
    reason = 'unknown command "export-text"; expected rows or check'
    if mode == "uncertain":
        reason = "[TIMEOUT] " + reason
    print(json.dumps({"error": reason}))
    sys.exit(1)
if mode == "array":
    print(json.dumps([False, "[REFUSED] hidden-value-z"]))
    sys.exit(0)
if mode in ("before", "attempted", "malformed"):
    refusal = dict(error="[REFUSED] hidden-value-z", pressed=mode == "attempted")
    if mode == "malformed":
        refusal["extra"] = True
    print(json.dumps(refusal))
    sys.exit(0)
if mode in ("[TIMEOUT]", "[NOT_FRONTMOST]"):
    print(json.dumps({"error": mode + " hidden-value-z"}))
    sys.exit(1)
path = Path(folder) / ("KakaoTalk_Chat_" + title.replace("/", ":") + "_2026-09-10-20-00-01.csv")
csv = 'Date,User,Message\n2026-09-10 18:58:01,"Synthetic Own","hidden-value-z"\n'
if mode != "short":
    csv += ',"","The message has been deleted."\n'
if mode == "invalid":
    csv += "bad-record\n"
if mode == "unknown-undated":
    csv += ',"","Unverified notice"\n'
if mode == "symlink":
    path.symlink_to(script)
elif mode != "old":
    with path.open("x", encoding="utf-8-sig") as f:
        f.write(csv)
if mode == "multiple":
    (path.parent / "other.csv").touch()
s = path.stat()
name = path.name.replace(":", "/") if mode == "separator" else path.name
print(json.dumps(dict(file=name, device=s.st_dev, inode=s.st_ino + int(mode == "swapped"), size=s.st_size)))
"#).unwrap();
        (config, client, folder)
    }

    fn export_pass(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
    ) -> (CycleReport, Vec<String>) {
        let _collector = state::collection_lock(dir).unwrap();
        let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            true,
            &mut |_| {},
            Some(Box::new(ClosingUi {
                closed: closed.clone(),
            })),
        );
        (report, closed.take())
    }

    /// Seed the Sunday sweep, then make only the first room due on Monday.
    fn due_export_rig(dir: &Path, observations: u8) -> (Config, KakaoClient, String) {
        let (mut config, client, _) = export_rig(dir, "short");
        config.timezone = Some(state::kst());
        config.collect.skip_unchanged = true;
        config.chats.push(ChatConfig {
            name: "Quiet".into(),
            enabled: true,
            ..Default::default()
        });
        set_chats(
            client.driver(),
            &[(BUDDY, "2026-09-10"), ("Quiet", "2026-09-10")],
        );
        config.export.enabled = false;
        config.test_now = Some(state::parse_rfc3339("2026-11-22T12:00:00+09:00").unwrap());
        let first = export_pass(dir, &config, &client).0;
        assert_eq!(first.new_messages, 6);
        config.export.enabled = true;
        config.test_now = Some(state::parse_rfc3339("2026-11-23T12:00:00+09:00").unwrap());
        let mut history = SkipHistory::begin(&config, dir).unwrap();
        let slug = first.rooms[0].slug.clone();
        history.clean.insert(slug.clone(), observations);
        history
            .clean
            .insert(first.rooms[1].slug.clone(), SHADOW_RUNS);
        history.save(dir);
        (config, client, slug)
    }

    #[test]
    fn due_export_reads_the_room_and_imports_without_resetting_either_skip_history() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = due_export_rig(dir, SHADOW_RUNS);
        let report = export_pass(dir, &config, &client).0;
        assert_eq!((report.skipped_unchanged, report.rooms.len()), (1, 1));
        let room = &report.rooms[0];
        assert_eq!(room.chat, BUDDY);
        assert!(room.would_skip && room.read > 0);
        assert_eq!((room.new, report.new_messages), (1, 1));
        assert_eq!(log_count(dir, "export: english=driver-labels written=1"), 1);
        assert_eq!(log_count(dir, "would skip 1 of 1 rooms; 0 had news: []"), 1);
        assert!(!dir.join("would-skip-dumps").exists());

        config.test_now = Some(state::parse_rfc3339("2026-11-24T12:00:00+09:00").unwrap());
        let next = export_pass(dir, &config, &client).0;
        assert_eq!(next.skipped_unchanged, 2);
        assert!(next.rooms.is_empty());
    }

    #[test]
    fn due_export_preserves_partial_skip_evidence_only_if_otherwise_eligible() {
        for eligible in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, slug) = due_export_rig(dir, SHADOW_RUNS - 1);
            if !eligible {
                set_chats(
                    client.driver(),
                    &[(BUDDY, "2026-11-23"), ("Quiet", "2026-09-10")],
                );
            }
            let report = export_pass(dir, &config, &client).0;
            assert_eq!(report.rooms[0].would_skip, eligible);
            assert_eq!(report.new_messages, 1);
            let history = SkipHistory::begin(&config, dir).unwrap();
            assert_eq!(
                history.clean.get(&slug).copied(),
                eligible.then_some(SHADOW_RUNS - 1)
            );
            assert_eq!(history.clean["quiet"], SHADOW_RUNS);
        }
    }

    #[test]
    fn due_export_still_resets_skip_history_on_live_news() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, slug) = due_export_rig(dir, SHADOW_RUNS);
        let changed = include_str!("../fixtures/native/one-to-one-en.json")
            .replace("See you then.", "New message")
            .replace("7:01 PM", "7:02 PM");
        std::fs::write(
            format!("{}.read.{BUDDY}", client.driver().display()),
            changed,
        )
        .unwrap();
        let report = export_pass(dir, &config, &client).0;
        assert!(report.rooms[0].would_skip && !report.rooms[0].truncated);
        assert_eq!(report.new_messages, 2);
        assert_eq!(log_count(dir, "export: english=driver-labels written=1"), 1);
        assert_eq!(log_count(dir, &format!("1 had news: [{slug}]")), 1);
        assert!(dir.join("would-skip-dumps").is_dir());
        assert!(!dir.join(SKIP_HISTORY).exists());
    }

    #[test]
    fn text_export_requires_both_switches_and_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        for (enabled, allowed, mode) in [
            (false, true, 0o700),
            (true, false, 0o700),
            (true, true, 0o750),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, folder) = export_rig(dir, "ok");
            config.export.enabled = enabled;
            config.chats[0].export_allowed = allowed;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            let (report, _) = export_pass(dir, &config, &client);
            assert!(report.rooms[0].error.is_none());
            assert_eq!(log_count(dir, "mode 0700"), usize::from(enabled && allowed));
            assert!(!driver_args(client.driver())
                .iter()
                .any(|s| s.starts_with("export-text ")));
            assert!(crate::native::export_reviews(dir).unwrap().is_empty());
        }
    }

    #[test]
    fn text_export_checks_own_name_and_folder_before_starting_the_driver() {
        for missing in ["kakao.own_name", "export.folder"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, _) = export_rig(dir, "ok");
            if missing == "kakao.own_name" {
                config.kakao.own_name = Some("  ".into());
            } else {
                config.export.folder = None;
            }
            let (report, _) = export_pass(dir, &config, &client);
            assert!(report.rooms[0].error.is_none());
            assert_eq!(log_count(dir, missing), 1);
            assert_eq!(report.new_messages, 3);
            assert!(!driver_args(client.driver())
                .iter()
                .any(|s| s.starts_with("export-text ")));
            assert!(crate::native::export_reviews(dir).unwrap().is_empty());
        }
    }

    fn add_export_room(config: &mut Config, client: &KakaoClient, second: &str) {
        config.chats.push(ChatConfig {
            name: second.into(),
            enabled: true,
            export_allowed: true,
            ..Default::default()
        });
        set_chats(client.driver(), &[(BUDDY, "Sep 15"), (second, "Sep 15")]);
        set_open_reply(client.driver(), second, Some(r#"{"window":72}"#));
        let scan = client.chats_native_at(config.now().date()).unwrap();
        let entries = crate::rooms::merge(&scan, config, None);
        crate::rooms::write_rooms_file(
            &config.sync_root(),
            &crate::rooms::rooms_file(entries, 0, 1),
        )
        .unwrap();
    }

    #[test]
    fn text_export_menu_close_keeps_later_due_reads_in_the_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = due_export_rig(dir, SHADOW_RUNS);
        config.chats[1].export_allowed = true;
        // Changing the grant changes the history profile. Qualify this
        // room under the new profile so it would otherwise be skipped.
        let mut history = SkipHistory::begin(&config, dir).unwrap();
        history.clean.insert("quiet".into(), SHADOW_RUNS);
        history.save(dir);
        std::fs::write(
            client.driver().with_extension("mode"),
            r#"reply:{"menu_closed":true}"#,
        )
        .unwrap();
        let report = export_pass(dir, &config, &client).0;
        assert_eq!((report.skipped_unchanged, report.rooms.len()), (0, 2));
        assert!(report.rooms[1].would_skip && report.rooms[1].read > 0);
        assert_eq!(log_count(dir, "Chatroom Settings"), 1);
        assert_eq!(
            SkipHistory::begin(&config, dir).unwrap().clean["quiet"],
            SHADOW_RUNS
        );
    }

    #[test]
    fn text_export_verified_menu_close_defers_only_exports_for_one_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = export_rig(dir, r#"reply:{"menu_closed":true}"#);
        add_export_room(&mut config, &client, "Sample Pal");
        config.files.enabled = true;
        config.files.download_dir = Some(dir.display().to_string());
        config.chats[1].files_allowed = true;
        let other = dir.join("exports/another.pending");
        std::fs::create_dir(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "Another").unwrap();
        let report = {
            let _collector = state::collection_lock(dir).unwrap();
            native_cycle(dir, &config, &client, &[])
        };
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 2);
        assert!(report.rooms.iter().all(|r| r.read > 0 && r.error.is_none()));
        assert_eq!(report.rooms[1].files, 1);
        assert_eq!(log_count(dir, "Chatroom Settings"), 1);
        assert_eq!(std::fs::read(&other).unwrap(), b"Another");
        for room in &report.rooms {
            let state = crate::native::ExportState::new(dir, &room.slug);
            assert!(!state.pending());
            assert!(state.due(config.now().timestamp()).unwrap());
        }
        let calls = driver_args(client.driver());
        // The unrelated marker also causes a check at cycle start.
        let first = calls
            .iter()
            .position(|s| s.starts_with("export-text "))
            .unwrap();
        assert!(calls[first].starts_with("export-text Sample Buddy "));
        assert_eq!(calls[first + 1], "export-check");
        assert!(calls[first + 2..]
            .iter()
            .all(|s| !s.starts_with("export-") && !s.starts_with("probe")));

        std::fs::write(client.driver().with_extension("mode"), "short").unwrap();
        let next = export_pass(dir, &config, &client).0;
        assert!(!next.collection_blocked);
        assert_eq!(log_count(dir, "export: english=driver-labels"), 2);
        assert!(other.is_file());
    }

    #[test]
    fn text_export_hold_only_affects_one_room_and_never_latches_the_queue() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = export_rig(dir, "[TIMEOUT]");
        config.send.enabled = true;
        let mut runtime = RuntimeInfo::default();
        let pass = |config: &Config, runtime: &mut RuntimeInfo| {
            let _lock = state::collection_lock(dir).unwrap();
            poll_once_with_guard(
                config,
                &config.managed_chats(),
                &client,
                dir,
                runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                true,
                &mut |_| {},
                Some(Box::new(ClosingUi {
                    closed: Default::default(),
                })),
            )
        };
        let second = "Sample Pal";
        add_export_room(&mut config, &client, second);
        let failed = pass(&config, &mut runtime);
        assert!(failed.collection_blocked);
        assert_eq!(failed.rooms.len(), 1);
        assert!(failed.rooms[0].error.is_none());
        assert_eq!(log_count(dir, "[TIMEOUT]"), 1);
        let held = &failed.rooms[0].slug;
        let marker = dir.join("exports").join(format!("{held}.pending"));
        assert!(marker.is_file());
        assert!(state::LastRead::load(dir).date_of(held, BUDDY).is_some());
        assert!(!send_queue_due(&config, &runtime, false, false, None));
        assert!(!driver_args(client.driver())
            .iter()
            .any(|c| c.starts_with("export-check") || c.starts_with("open Sample Pal")));

        // A menu or unreadable reply blocks even a fresh process, before
        // status or any input. Closing it restores the queue during idle.
        let check = client.driver().with_extension("export-check");
        for reply in [
            r#"{"clear":false}"#,
            "[true]",
            "bad",
            r#"{"clear":true,"error":"unclear"}"#,
            r#"{"background_empty":true,"clear":true}"#,
            r#"{"background_empty":false}"#,
        ] {
            std::fs::write(&check, reply).unwrap();
            let start = driver_args(client.driver()).len();
            let mut restarted = RuntimeInfo::default();
            let blocked = pass(&config, &mut restarted);
            assert!(blocked.collection_blocked && blocked.rooms.is_empty());
            assert!(restarted.driver_block.as_deref().unwrap().contains(BUDDY));
            assert_eq!(&driver_args(client.driver())[start..], ["export-check"]);
        }
        let rt = std::sync::RwLock::new(runtime);
        let now = std::time::Instant::now();
        let mut recovery = IdleRecovery::default();
        let settings = dir.join("config.yaml");
        config.save(&settings).unwrap();
        let probe = || idle_probe(&config, &settings, dir, client.driver());
        std::fs::write(
            client.driver().with_extension("probe"),
            r#"{"ok":true,"ready":true,"background_empty":false}"#,
        )
        .unwrap();
        recovery.check(dir, &rt, now, || panic!("backoff"));
        recovery.check(dir, &rt, now + BLOCK_RETRY_MIN, probe);
        assert!(!send_queue_due(
            &config,
            &rt.read().unwrap(),
            false,
            false,
            None
        ));
        std::fs::write(check, r#"{"clear":true}"#).unwrap();
        recovery.check(dir, &rt, now + BLOCK_RETRY_MIN * 3, probe);
        let mut runtime = rt.into_inner().unwrap();
        assert!(send_queue_due(&config, &runtime, false, false, None));
        assert!(marker.is_file());

        std::fs::write(client.driver().with_extension("mode"), "short").unwrap();
        let next = pass(&config, &mut runtime);
        assert_eq!(next.rooms.len(), 2);
        assert!(next
            .rooms
            .iter()
            .all(|room| room.read > 0 && room.error.is_none()));
        assert_eq!(log_count(dir, "export: english=driver-labels"), 1);
        assert!(marker.is_file());
        std::fs::rename(&marker, marker.with_extension("reviewed")).unwrap();
        assert!(send_queue_due(&config, &runtime, false, false, None));
        let reviewed = pass(&config, &mut runtime);
        assert!(reviewed.rooms.iter().all(|room| room.error.is_none()));
        assert_eq!(log_count(dir, "export: english=driver-labels"), 2);
        let calls = driver_args(client.driver());
        for (name, expected) in [(BUDDY, 2), (second, 1)] {
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.starts_with(&format!("export-text {name} ")))
                    .count(),
                expected
            );
        }
    }

    #[test]
    fn text_export_failed_import_keeps_the_marker_without_starting_seven_days() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = export_rig(dir, "unknown-undated");
        let first = state::parse_rfc3339("2026-09-11T19:00:00+09:00").unwrap();
        config.test_now = Some(first);
        let failed = export_pass(dir, &config, &client).0;
        let slug = &failed.rooms[0].slug;
        assert!(failed.rooms[0].error.is_none() && !failed.collection_blocked);
        assert_eq!(log_count(dir, "unnamed deletion"), 1);
        assert_eq!(log_count(dir, "--english"), 0);
        let marker = dir.join(format!("exports/{slug}.pending"));
        std::fs::rename(&marker, marker.with_extension("reviewed")).unwrap();
        let history = crate::native::ExportState::new(dir, slug);
        assert!(history.due(first).unwrap());
        std::fs::write(marker.with_extension("completed"), "broken").unwrap();
        assert!(history.due(first).is_err());
    }

    #[test]
    fn text_export_imports_under_the_collection_lock_and_removes_only_its_csv() {
        for mode in ["ok", "short"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, folder) = export_rig(dir, mode);
            let first = state::parse_rfc3339("2026-09-11T19:00:00+09:00").unwrap();
            std::fs::write(folder.join("older.csv"), b"keep").unwrap();
            for (seconds, expected, due) in [(0, 4, true), (604799, 0, false), (604800, 0, true)] {
                config.test_now = Some(first + jiff::SignedDuration::from_secs(seconds));
                let (report, closed) = export_pass(dir, &config, &client);
                assert_eq!(report.rooms[0].error, None);
                assert_eq!(report.new_messages, expected);
                assert_eq!(!closed.is_empty(), due);
                assert!(report.rooms[0].read > 0);
                assert!(crate::native::export_reviews(dir).unwrap().is_empty());
                assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
                assert_eq!(std::fs::read(folder.join("older.csv")).unwrap(), b"keep");
            }
            assert_eq!(log_count(dir, "export: english=driver-labels"), 2);
            assert!(driver_args(client.driver())
                .iter()
                .any(|line| line.starts_with("read ") && line.contains("--keep-window")));
            assert_eq!(log_count(dir, "hidden-value-z"), 0);
            assert_eq!(log_count(dir, "KakaoTalk_Chat_"), 0);
        }
    }

    #[test]
    fn text_export_proven_refusal_before_first_press_clears_only_its_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = export_rig(dir, "before");
        let other = dir.join("exports/another.pending");
        std::fs::create_dir(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "Another").unwrap();
        let (report, closed) = export_pass(dir, &config, &client);
        assert!(report.rooms[0].error.is_none() && !closed.is_empty());
        assert!(!report.collection_blocked);
        assert!(state::LastRead::load(dir)
            .date_of(&report.rooms[0].slug, BUDDY)
            .is_some());
        assert_eq!(log_count(dir, "[REFUSED]"), 1);
        assert_eq!(log_count(dir, "hidden-value-z"), 0);
        assert!(other.is_file());
        assert_eq!(crate::native::export_reviews(dir).unwrap().len(), 1);
        assert_eq!(
            driver_args(client.driver())
                .iter()
                .filter(|s| s.starts_with("export-text "))
                .count(),
            1
        );
    }

    #[test]
    fn text_export_refusal_does_not_starve_later_rooms_but_an_open_or_unreadable_ui_stops_input() {
        let closed_menu = r#"reply:{"menu_closed":true}"#;
        for (mode, reply, diagnostic, proceed) in [
            (
                r#"reply:{"pressed":false,"error":"[REFUSED] export-step:menu"}"#,
                r#"{"clear":true}"#,
                "room Menu button",
                true,
            ),
            (closed_menu, r#"{"clear":false}"#, "menu is open", false),
            (closed_menu, "unreadable", "check was incomplete", false),
            (
                closed_menu,
                r#"{"background_empty":true}"#,
                "check was incomplete",
                false,
            ),
            ("before", r#"{"clear":true}"#, "[REFUSED]", true),
            ("before", r#"{"clear":false}"#, "menu is open", false),
            ("before", "unreadable", "check was incomplete", false),
            (
                "before",
                r#"{"background_empty":true}"#,
                "check was incomplete",
                false,
            ),
            ("outdated", "unavailable", "Update the driver", true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, _) = export_rig(dir, mode);
            let driver = client.driver();
            let second = "Sample Pal";
            config.chats.push(ChatConfig {
                name: second.into(),
                enabled: true,
                ..Default::default()
            });
            set_chats(driver, &[(BUDDY, "Sep 15"), (second, "Sep 15")]);
            std::fs::write(driver.with_extension("export-check"), reply).unwrap();
            for cycle in 1..=2 {
                let start = driver_args(driver).len();
                let (report, closed) = export_pass(dir, &config, &client);
                assert_eq!(report.collection_blocked, !proceed, "{mode} {reply}");
                assert_eq!(report.rooms.len(), if proceed { 2 } else { 1 });
                assert!(report
                    .rooms
                    .iter()
                    .all(|room| room.read > 0 && room.error.is_none()));
                assert!(crate::native::export_reviews(dir).unwrap().is_empty());
                assert_eq!(log_count(dir, diagnostic), cycle);
                let calls = &driver_args(driver)[start..];
                assert_eq!(
                    calls
                        .iter()
                        .filter(|s| s.starts_with("export-text "))
                        .count(),
                    1
                );
                assert_eq!(
                    calls.iter().filter(|s| *s == "export-check").count(),
                    usize::from(mode != "outdated"),
                    "{mode} {reply}"
                );
                assert_eq!(
                    calls.iter().any(|s| s.starts_with("open Sample Pal")),
                    proceed
                );
                assert_eq!(
                    calls.iter().any(|s| s.starts_with("read Sample Pal")),
                    proceed
                );
                assert_eq!(!closed.is_empty(), proceed);
                if !proceed {
                    assert_eq!(calls.last().unwrap(), "export-check");
                }
            }
        }
    }

    #[test]
    fn export_background_activation_requires_a_second_clear_read_before_collection() {
        for (after, diagnostic) in [
            (r#"{"clear":true}"#, None),
            (r#"{"clear":false}"#, Some("menu is open")),
            (r#"{"background_empty":true}"#, Some("check was incomplete")),
            ("unreadable", Some("check was incomplete")),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &[BUDDY]);
            std::fs::create_dir(dir.join("exports")).unwrap();
            std::fs::write(dir.join("exports/example.pending"), "Example Room").unwrap();
            std::fs::write(
                driver.with_extension("export-check.once"),
                r#"{"background_empty":true}"#,
            )
            .unwrap();
            std::fs::write(
                driver.with_extension("probe"),
                r#"{"ok":true,"ready":false,"background_empty":true}"#,
            )
            .unwrap();
            std::fs::write(
                driver.with_extension("activate"),
                r#"{"ok":true,"ready":true,"background_empty":false}"#,
            )
            .unwrap();
            std::fs::write(driver.with_extension("export-check"), after).unwrap();
            let report = export_pass(dir, &config, &client).0;
            let calls = driver_args(&driver);
            assert_eq!(
                &calls[..4],
                ["export-check", "probe", "probe --activate", "export-check"]
            );
            if let Some(reason) = diagnostic {
                assert!(report.collection_blocked && report.rooms.is_empty());
                assert_eq!(log_count(dir, reason), 1);
                assert_eq!(
                    log_count(dir, "reopen the main window"),
                    usize::from(reason == "check was incomplete")
                );
                assert_eq!(log_count(dir, "Example Room"), 1);
                assert_eq!(calls.len(), 4);
            } else {
                assert!(!report.collection_blocked && report.rooms[0].read > 0);
                assert!(calls[4].starts_with("status "));
            }
        }
    }

    #[test]
    fn text_export_slashes_are_colons_only_in_the_disk_basename() {
        for mode in ["ok", "separator"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (_, client, folder) = export_rig(dir, mode);
            let room = "Sample/One/Two";
            files::run_driver(client.driver(), &["open", room], Duration::from_secs(3)).unwrap();
            let state = crate::native::ExportState::new(dir, "example");
            let saved = crate::native::export_text(
                client.driver(),
                room,
                &folder.canonicalize().unwrap(),
                &state,
            );
            assert!(folder
                .join("KakaoTalk_Chat_Sample:One:Two_2026-09-10-20-00-01.csv")
                .is_file());
            assert_eq!(saved.is_ok(), mode == "ok");
            assert!(driver_args(client.driver())
                .iter()
                .any(|line| line.starts_with("export-text Sample/One/Two ")));
        }
    }

    #[test]
    fn text_export_does_not_delete_a_replacement_after_opening_the_csv() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (_, client, folder) = export_rig(dir, "ok");
        files::run_driver(client.driver(), &["open", BUDDY], Duration::from_secs(3)).unwrap();
        let state = crate::native::ExportState::new(dir, "sample-buddy");
        let saved = crate::native::export_text(
            client.driver(),
            BUDDY,
            &folder.canonicalize().unwrap(),
            &state,
        )
        .unwrap();
        let path = std::fs::read_dir(&folder)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::rename(&path, folder.join("moved.csv")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert!(saved.remove(&state).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"replacement");
        assert!(folder.join("moved.csv").exists());
        assert!(state.pending());
    }

    #[test]
    fn text_export_never_repeats_an_uncertain_press_or_deletes_an_unverified_file() {
        for (mode, detail) in [
            (
                "fail:[REFUSED] export-step:settings",
                "[REFUSED] Export stopped at Chatroom Settings",
            ),
            (
                "fail:[TIMEOUT] export-step:menu-close",
                "[TIMEOUT] Export stopped at closing the room menu",
            ),
            (
                "fail:[NOT_FRONTMOST] export-step:save",
                "[NOT_FRONTMOST] Export stopped at Save",
            ),
            (
                "fail:[REFUSED] export-step:settings-hidden-value-z",
                "Export stopped. Check the settings window",
            ),
            (
                r#"reply:{"menu_closed":true,"extra":"hidden-value-z"}"#,
                "ambiguous",
            ),
            (
                r#"reply:{"menu_closed":false,"menu_closed":true}"#,
                "ambiguous",
            ),
            (r#"reply:{"menu_closed":false}"#, "ambiguous"),
            (r#"reply:{"menu_closed":"true"}"#, "ambiguous"),
            ("reply:[true]", "ambiguous"),
            (
                r#"nonzero:{"menu_closed":true}"#,
                "Export stopped. Check the settings window",
            ),
            ("[TIMEOUT]", "[TIMEOUT]"),
            ("[NOT_FRONTMOST]", "[NOT_FRONTMOST]"),
            (
                "fail:[REFUSED] export-step:folder-open",
                "[REFUSED] Export stopped while opening the folder list",
            ),
            (
                "fail:[TIMEOUT] export-step:folder-choose",
                "[TIMEOUT] Export stopped while choosing the export folder",
            ),
            (
                "fail:[NOT_FRONTMOST] export-step:folder-close",
                "[NOT_FRONTMOST] Export stopped while closing the folder list",
            ),
            ("fail:[REFUSED] export-folder:unavailable", "Save once by hand"),
            ("fail:[REFUSED] export-folder:repeated", "distinctive name"),
            (
                "fail:[REFUSED] export-folder:repeated hidden-value-z",
                "Export stopped. Check the settings window",
            ),
            (
                "fail:[REFUSED] folder mismatch. Save once by hand in the configured private export folder.",
                "Save once by hand",
            ),
            (
                "fail:[REFUSED] export missing. Check for another folder with the same name. Nothing was deleted.",
                "same name",
            ),
            ("invalid", "Export kept"),
            ("unknown-undated", "Export kept"),
            ("multiple", "ambiguous"),
            ("symlink", "ambiguous"),
            ("old", "ambiguous"),
            ("swapped", "ambiguous"),
            ("attempted", "ambiguous"),
            ("malformed", "ambiguous"),
            ("array", "ambiguous"),
            ("uncertain", "[TIMEOUT]"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, folder) = export_rig(dir, mode);
            let csv = folder.join("KakaoTalk_Chat_Sample Buddy_2026-09-10-20-00-01.csv");
            if mode == "old" {
                std::fs::write(&csv, b"original").unwrap();
            }
            let (report, closed) = export_pass(dir, &config, &client);
            assert!(report.rooms[0].error.is_none());
            assert_eq!(log_count(dir, detail), 1, "{mode}");
            assert_eq!(log_count(dir, "hidden-value-z"), 0);
            let uncertain = !matches!(mode, "invalid" | "unknown-undated");
            assert_eq!(report.collection_blocked, uncertain, "{mode}");
            assert_eq!(closed.is_empty(), uncertain, "{mode}");
            assert_eq!(report.new_messages, 3);
            assert!(crate::native::export_reviews(dir).unwrap()[0].contains(BUDDY));
            let calls = driver_args(client.driver());
            assert_eq!(
                calls
                    .iter()
                    .filter(|s| s.starts_with("export-text "))
                    .count(),
                1
            );
            let mut later = config.clone();
            later.test_now =
                Some(config.now().timestamp() + jiff::SignedDuration::from_hours(24 * 30));
            let retry = export_pass(dir, &later, &client).0;
            assert!(!retry.collection_blocked);
            assert!(retry.rooms[0].read > 0 && retry.rooms[0].error.is_none());
            assert_eq!(
                driver_args(client.driver())
                    .iter()
                    .filter(|s| s.starts_with("export-text "))
                    .count(),
                1
            );
            if matches!(
                mode,
                "unknown-undated" | "invalid" | "multiple" | "symlink" | "old" | "swapped"
            ) {
                assert!(csv.symlink_metadata().is_ok());
            }
            if mode == "old" {
                assert_eq!(std::fs::read(csv).unwrap(), b"original");
            }
        }
    }

    const BUDDY: &str = "Sample Buddy";
    const REFUSED: &str =
        r#"{"error":"[REFUSED] the key window is not the KakaoTalk main window"}"#;

    /// A refusal is final and counts the room; two failed cycles
    /// publish 2 in `rooms_failing`; a clean read resets it; a failed open is
    /// the room's error and still counts; every strategy is logged,
    /// `existing` too, with its scan.
    #[test]
    fn native_failures_count_per_room_and_rooms_failing_reaches_two_then_resets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        set_open_reply(&driver, BUDDY, Some(REFUSED));

        for cycle in 1..=2 {
            let report = native_cycle(dir, &config, &client, &[]);
            let room = &report.rooms[0];
            assert!(
                room.error.as_deref().unwrap().contains("[REFUSED]"),
                "{room:?}"
            );
            assert_eq!(room.native_failures, 1);
            let slug = room.slug.clone();
            assert_eq!(
                heartbeat_failing(&config, dir),
                serde_json::json!([{"slug": slug, "count": cycle}])
            );
        }
        // The refusal is final: the driver never got as far as `read`.
        assert!(!driver_args(&driver)
            .iter()
            .any(|line| line.starts_with("read")));

        set_open_reply(&driver, BUDDY, None);
        let report = native_cycle(dir, &config, &client, &[]);
        assert!(report.rooms[0].error.is_none(), "{:?}", report.rooms[0]);
        assert_eq!(report.rooms[0].native_failures, 0);
        assert_eq!(report.rooms[0].engine, kakao::ENGINE_NATIVE);
        assert_eq!(heartbeat_failing(&config, dir), serde_json::json!([]));
        assert_eq!(
            log_count(dir, "native open Sample Buddy: strategy list_select"),
            1
        );

        assert_eq!(log_count(dir, "needed a second read"), 0);
        // Rows that needed a second read are logged.
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","unreadable_rows":2}"#,
            ),
        );
        native_cycle(dir, &config, &client, &[]);
        assert_eq!(
            log_count(
                dir,
                "native open Sample Buddy: 2 chat-list rows needed a second read"
            ),
            1
        );

        // `existing` is logged too, with its scan.
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":false,"strategy":"existing","tried":["existing"],"scan_ms":15000}"#,
            ),
        );
        let report = native_cycle(dir, &config, &client, &[]);
        assert_eq!(report.rooms[0].open_scan_ms, 15000);
        assert_eq!(
            log_count(
                dir,
                "native open Sample Buddy: strategy existing, scan 15000 ms"
            ),
            1
        );

        // A whole-list rescan is logged; none so far.
        assert_eq!(log_count(dir, "rescans"), 0);
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":false,"strategy":"existing","tried":["existing"],"unreadable_rows":3,"rescans":1}"#,
            ),
        );
        native_cycle(dir, &config, &client, &[]);
        assert_eq!(log_count(dir, "native open Sample Buddy: rescans 1"), 1);

        // The strategy line carries the time spent in whole-list passes,
        // and each pass's and the list size.
        assert_eq!(log_count(dir, "scan 29000 ms"), 0);
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","unreadable_rows":0,"rescans":0,"scan_ms":29000,"passes_ms":[14000,15000],"list_rows":1200}"#,
            ),
        );
        native_cycle(dir, &config, &client, &[]);
        assert_eq!(
            log_count(
                dir,
                "native open Sample Buddy: strategy list_select, scan 29000 ms (passes 14000+15000 ms, 1200 rows)"
            ),
            1
        );

        // A failed open is the room's error for the cycle — there is no
        // second reader to stand in — and still counts as failing.
        set_open_reply(
            &driver,
            BUDDY,
            Some(r#"{"error":"[WINDOW_NOT_READY] chat window for 'Sample Buddy' did not open"}"#),
        );
        let report = native_cycle(dir, &config, &client, &[]);
        let room = &report.rooms[0];
        assert!(
            room.error.as_deref().unwrap().contains("WINDOW_NOT_READY"),
            "{room:?}"
        );
        assert_eq!(room.native_failures, 1);
        assert_eq!(heartbeat_failing(&config, dir)[0]["count"], 1);
    }

    /// The focus retries' waits, zeroed.
    const NO_FOCUS_WAIT: [Duration; 3] = [Duration::ZERO; 3];
    const NOT_FRONTMOST: &str = r#"{"error":"[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: Sample Clip com.example.clip): quit or dismiss the app holding focus, then retry"}"#;
    const PAL: &str = "Sample Pal";

    fn opens_of(driver: &Path, room: &str) -> usize {
        let open = format!("open {room}");
        driver_args(driver)
            .iter()
            .filter(|line| **line == open)
            .count()
    }

    /// One cycle over every managed room with the pause honored.
    fn focus_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        runtime: &mut RuntimeInfo,
    ) -> CycleReport {
        poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            true,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        )
    }

    /// `[NOT_FRONTMOST]` twice, then an open: the room is read, the
    /// cycle is not blocked and no failure counts; each retry logs the
    /// holder. A slow activation rides on the strategy line, a quick one
    /// does not.
    #[test]
    fn a_not_frontmost_open_is_retried_and_the_room_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        let opened = r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","scan_ms":15000,"activation_ms":1500}"#;
        set_open_seq(&driver, BUDDY, &[NOT_FRONTMOST, NOT_FRONTMOST, opened]);
        let mut runtime = RuntimeInfo::default();
        let report = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert!(report.rooms[0].error.is_none(), "{:?}", report.rooms[0]);
        assert_eq!(report.rooms[0].native_failures, 0);
        assert!(report.new_messages > 0);
        assert_eq!(opens_of(&driver, BUDDY), 3);
        assert_eq!(heartbeat_failing(&config, dir), serde_json::json!([]));
        for attempt in ["attempt 1/4", "attempt 2/4"] {
            assert_eq!(
                log_count(
                    dir,
                    &format!(
                        "(focused: Sample Clip com.example.clip): quit or dismiss the app holding focus, then retry ({attempt})"
                    )
                ),
                1,
                "{attempt}"
            );
        }
        assert_eq!(log_count(dir, "attempt 3/4"), 0);
        assert!(runtime.block_logged.is_none());
        assert_eq!(
            log_count(
                dir,
                "native open Sample Buddy: strategy list_select, scan 15000 ms, activation 1500 ms"
            ),
            1
        );

        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","activation_ms":999}"#,
            ),
        );
        focus_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(log_count(dir, "activation 999"), 0);
        assert_eq!(
            log_count(dir, "native open Sample Buddy: strategy list_select"),
            2
        );
    }

    /// `[NOT_FRONTMOST]` through every retry blocks the cycle like a
    /// failed guard: later rooms are not attempted, the blocked room is not
    /// counted or recorded, `kakao.block` names the holder and the step, and
    /// the daily claim is released for the backoff to retry.
    #[test]
    fn a_persistent_not_frontmost_blocks_the_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let third = "Sample Third";
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL, third]);
        set_open_seq(&driver, PAL, &[NOT_FRONTMOST; 4]);
        let mut runtime = RuntimeInfo::default();
        let report = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(report.rooms[0].chat, BUDDY);
        assert_eq!(opens_of(&driver, PAL), 4);
        let args = driver_args(&driver);
        assert!(
            !args.iter().any(|line| line.starts_with("read Sample Pal")),
            "{args:?}"
        );
        assert!(!args.iter().any(|line| line.contains(third)), "{args:?}");
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        assert_eq!(heartbeat_failing(&config, dir), serde_json::json!([]));
        assert_eq!(log_count(dir, "(attempt 3/4); retrying in 0s"), 1);
        assert_eq!(log_count(dir, "attempt 4/4"), 0);
        let block = runtime.block_logged.clone().unwrap();
        assert!(block.contains("[NOT_FRONTMOST]"), "{block}");
        assert!(
            block.contains("focused: Sample Clip com.example.clip"),
            "{block}"
        );
        assert!(
            block.ends_with(
                "(focused: Sample Clip com.example.clip): quit or dismiss the app holding focus, then retry (on Sample Pal, still after 3 retries over 0s; the cycle retries by itself)"
            ),
            "{block}"
        );
        assert_eq!(block.matches("quit or dismiss").count(), 1, "{block}");
        assert_eq!(runtime.kakao_ready, Some(false));
        assert_eq!(log_count(dir, "collection blocked: "), 1);
        assert!(should_unclaim_interrupted_daily(&config, &report, dir));
        let mut backoff = BlockBackoff::default();
        assert_eq!(
            after_scheduled_cycle(&report, &mut backoff),
            Some(BLOCK_RETRY_MIN)
        );
        // The record does not count the room it blocked at, as failed
        // or read.
        publish_cycle_record(&config, dir, &mut runtime, false, &report);
        let ended = cycle_record(&config).last_ended;
        assert_eq!(
            (ended.outcome, ended.rooms_read, ended.rooms_failed),
            (CycleOutcome::Blocked, 1, 0)
        );
    }

    /// A cycle blocked at the second room,
    /// after the first filed two messages (one with an estimated `sent_at`)
    /// and failed to write a third, then an unblocked rerun and a quiet
    /// cycle: every message is filed exactly once, the failed one on the
    /// rerun, and the blocked room's on the rerun.
    #[test]
    fn a_blocked_cycle_then_a_rerun_files_each_message_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL]);
        std::fs::write(
            format!("{}.read.{BUDDY}", driver.display()),
            read_dump(
                BUDDY,
                &[
                    // Before any date separator: its `sent_at` is estimated.
                    ("Hana Seo", "undated", "08:15", None),
                    ("Hana Seo", "dated one", "09:00", Some("2026-09-01")),
                    ("Hana Seo", "dated two", "09:00", Some("2026-09-02")),
                ],
            ),
        )
        .unwrap();
        let slugs = build_slug_map(&config, &config.sync_root()).unwrap();
        let room_dir = |room: &str| config.sync_root().join("messages").join(&slugs[room]);
        std::fs::create_dir_all(room_dir(BUDDY)).unwrap();
        let blocked_day = room_dir(BUDDY).join("2026-09-02");
        std::fs::write(&blocked_day, b"").unwrap();
        set_open_seq(&driver, PAL, &[NOT_FRONTMOST; 4]);
        let envelopes = |room: &str| -> usize {
            std::fs::read_dir(room_dir(room))
                .map(|days| {
                    days.flatten()
                        .filter(|day| day.path().is_dir())
                        .map(|day| std::fs::read_dir(day.path()).unwrap().count())
                        .sum()
                })
                .unwrap_or(0)
        };
        let mut runtime = RuntimeInfo::default();

        let blocked = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(blocked.collection_blocked);
        assert_eq!((blocked.rooms[0].read, blocked.rooms[0].new), (3, 2));
        assert_eq!(envelopes(BUDDY), 2);
        let estimated = std::fs::read_dir(room_dir(BUDDY))
            .unwrap()
            .flatten()
            .filter(|day| day.path().is_dir())
            .flat_map(|day| std::fs::read_dir(day.path()).unwrap().flatten())
            .filter(|file| {
                let raw = std::fs::read_to_string(file.path()).unwrap();
                serde_json::from_str::<serde_json::Value>(&raw).unwrap()["message"]
                    ["sent_at_estimated"]
                    == true
            })
            .count();
        assert_eq!(estimated, 1);
        assert_eq!(envelopes(PAL), 0);

        std::fs::remove_file(&blocked_day).unwrap();
        let rerun = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(!rerun.collection_blocked);
        assert_eq!(rerun.rooms.len(), 2);
        assert_eq!(rerun.rooms[0].new, 1);
        let pal_new = rerun.rooms[1].new;
        assert!(pal_new > 0);
        assert_eq!(envelopes(BUDDY), 3);
        assert_eq!(envelopes(PAL), pal_new);
        assert!(runtime.block_logged.is_none());

        let quiet = focus_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(quiet.new_messages, 0);
        assert_eq!((envelopes(BUDDY), envelopes(PAL)), (3, pal_new));
    }

    /// A pause set during a focus wait stops the room reads at once,
    /// with no further open, no block and nothing counted for the room.
    #[test]
    fn a_pause_during_a_focus_wait_stops_the_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL]);
        set_open_seq(&driver, PAL, &[NOT_FRONTMOST]);
        std::fs::write(format!("{}.open.{PAL}.pause", driver.display()), b"").unwrap();
        let mut runtime = RuntimeInfo::default();
        let report = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(state::is_paused(dir));
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(opens_of(&driver, PAL), 1);
        assert_eq!(log_count(dir, "paused mid-cycle; stopping room reads"), 1);
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        assert!(runtime.block_logged.is_none());
        // Stopped before every room: the daily claim is released.
        assert!(should_unclaim_interrupted_daily(&config, &report, dir));
    }

    /// The input guard's `[REFUSED] KakaoTalk is not frontmost` stays
    /// final for the room and counted, with no retry and no block.
    #[test]
    fn an_input_guard_not_frontmost_refusal_stays_final_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL]);
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"error":"[REFUSED] KakaoTalk is not frontmost (focused: Sample Clip com.example.clip) (scan 15000 ms)"}"#,
            ),
        );
        let mut runtime = RuntimeInfo::default();
        let report = focus_cycle(dir, &config, &client, &mut runtime);
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 2);
        let room = &report.rooms[0];
        assert!(
            room.error.as_deref().unwrap().contains("[REFUSED]"),
            "{room:?}"
        );
        assert_eq!(room.native_failures, 1);
        assert_eq!(opens_of(&driver, BUDDY), 1);
        assert_eq!(heartbeat_failing(&config, dir)[0]["count"], 1);
        assert_eq!(
            RoomsFailing::load(dir).rooms[&room.slug]
                .blocker
                .as_ref()
                .unwrap()
                .cause,
            kakao::BlockerCause::RefusedOther
        );
        assert!(report.rooms[1].error.is_none());
        assert!(runtime.block_logged.is_none());
    }

    /// A read that recovers through the stale-dump retry counts one
    /// `stale_retries` and no native failure; a read still stale after it is
    /// a native failure and no stale retry; a clean read counts neither.
    /// `open_scan_ms` covers both opens of a retry, and a refused
    /// open's comes from its message; the runtime sums both per cycle.
    #[test]
    fn stale_retries_and_open_scan_ms_count_per_room() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, mut client, driver) = native_rig(dir, &[BUDDY]);
        client.stale_retry_delay = Duration::ZERO;
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","scan_ms":19000}"#,
            ),
        );
        let read_reply = format!("{}.read.{BUDDY}", driver.display());
        let stale = r#"{"chat":"Sample Buddy","rows":[],"viewport_rows":9,"viewport_readable":0}"#;
        let mut runtime = RuntimeInfo::default();
        let cycle = |runtime: &mut RuntimeInfo| {
            let mut report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                false,
                &mut |_| {},
                Some(Box::new(OneFileUi {
                    downloads: dir.to_path_buf(),
                })),
            );
            report.rooms.remove(0)
        };

        // Stale once, then recovered.
        std::fs::write(format!("{read_reply}.once"), stale).unwrap();
        let room = cycle(&mut runtime);
        assert!(room.error.is_none(), "{room:?}");
        assert_eq!(
            (room.stale_retries, room.native_failures, room.open_scan_ms),
            (1, 0, 38000)
        );
        assert_eq!(
            (
                runtime.stale_retries_last_cycle,
                runtime.open_scan_ms_last_cycle
            ),
            (1, 38000)
        );
        assert_eq!(
            log_count(
                dir,
                "native read Sample Buddy: stale dump (0 rows, 0 of 9 viewport rows readable, \
                 after open scan 19000 ms); retried once: re-open scan 19000 ms, retry dump"
            ),
            1
        );

        // Still stale after the retry: final, a native failure only.
        std::fs::write(&read_reply, stale).unwrap();
        let room = cycle(&mut runtime);
        assert!(
            room.error
                .as_deref()
                .unwrap()
                .contains("still stale after retry"),
            "{room:?}"
        );
        assert_eq!(
            (room.stale_retries, room.native_failures, room.open_scan_ms),
            (0, 1, 38000)
        );
        assert_eq!(runtime.stale_retries_last_cycle, 0);
        std::fs::remove_file(&read_reply).unwrap();

        // A clean read: one open, no retry.
        let room = cycle(&mut runtime);
        assert_eq!(
            (room.stale_retries, room.native_failures, room.open_scan_ms),
            (0, 0, 19000)
        );
        assert_eq!(runtime.open_scan_ms_last_cycle, 19000);

        // A refusal after the scan: its time comes from the tally, and the
        // logged error carries it.
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"error":"[AMBIGUOUS] 2 chat-list rows are titled 'Sample Buddy' (0 rows unreadable on the first pass; scan 21000 ms)"}"#,
            ),
        );
        let room = cycle(&mut runtime);
        assert_eq!(
            (room.stale_retries, room.native_failures, room.open_scan_ms),
            (0, 1, 21000)
        );
        assert_eq!(runtime.open_scan_ms_last_cycle, 21000);
        assert_eq!(
            log_count(
                dir,
                "read failed for Sample Buddy: driver refused: agent-kakao-driver open: [AMBIGUOUS]"
            ),
            1
        );
        assert_eq!(log_count(dir, "scan 21000 ms"), 1);
    }

    /// Every dump's wait for the rendered transcript counts per room
    /// and per cycle, a failed read's too; a dump the driver slept for
    /// (more than one poll) gets one numbers-only line; a driver that does
    /// not wait counts none.
    #[test]
    fn read_waits_count_per_room_and_cycle_and_log_slow_dumps() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, mut client, driver) = native_rig(dir, &[BUDDY]);
        client.stale_retry_delay = Duration::ZERO;
        let read_reply = format!("{}.read.{BUDDY}", driver.display());
        let stale = r#"{"chat":"Sample Buddy","rows":[],"viewport_rows":0,"viewport_readable":0,
            "ready":false,"ready_wait_ms":4000,"polls":17,"framed_rows":0,"populated_rows":0,
            "dead_items":5}"#;
        // The rig's healthy dump, rendered after `ms` and `polls` dumps.
        let rendered = |ms: u64, polls: u32| {
            let mut dump: serde_json::Value =
                serde_json::from_str(include_str!("../fixtures/native/one-to-one-en.json"))
                    .unwrap();
            let rows = dump["rows"].as_array().unwrap().len();
            dump["ready"] = true.into();
            dump["ready_wait_ms"] = ms.into();
            dump["polls"] = polls.into();
            dump["framed_rows"] = rows.into();
            dump["populated_rows"] = (rows - 1).into();
            dump.to_string()
        };
        let mut runtime = RuntimeInfo::default();
        let cycle = |runtime: &mut RuntimeInfo| {
            let mut report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                false,
                &mut |_| {},
                Some(Box::new(OneFileUi {
                    downloads: dir.to_path_buf(),
                })),
            );
            report.rooms.remove(0)
        };
        let lines = || log_count(dir, "for the rendered transcript");

        // Not rendered by the bound, then rendered after 750 ms: both waits.
        std::fs::write(format!("{read_reply}.once"), stale).unwrap();
        std::fs::write(&read_reply, rendered(750, 4)).unwrap();
        let room = cycle(&mut runtime);
        assert_eq!(
            (room.stale_retries, room.native_failures),
            (1, 0),
            "{room:?}"
        );
        assert_eq!((room.read_wait_ms, room.read_not_ready), (4750, 1));
        assert_eq!(
            (
                runtime.read_wait_ms_last_cycle,
                runtime.read_not_ready_last_cycle
            ),
            (4750, 1)
        );
        assert_eq!(
            log_count(
                dir,
                "native read Sample Buddy: waited 4000 ms for the rendered transcript \
                 (framed 0/0, populated 0/0, dead 5, ready false)"
            ),
            1
        );
        assert_eq!(lines(), 2);

        // Rendered on the first dump (one poll, no sleep): counted, not logged.
        std::fs::write(&read_reply, rendered(0, 1)).unwrap();
        let room = cycle(&mut runtime);
        assert_eq!((room.read_wait_ms, room.read_not_ready), (0, 0));
        assert_eq!(lines(), 2);

        // Still stale after the retry: the failed read keeps both waits.
        std::fs::write(&read_reply, stale).unwrap();
        let room = cycle(&mut runtime);
        assert_eq!(room.native_failures, 1, "{room:?}");
        assert_eq!((room.read_wait_ms, room.read_not_ready), (8000, 2));
        assert_eq!(
            (
                runtime.read_wait_ms_last_cycle,
                runtime.read_not_ready_last_cycle
            ),
            (8000, 2)
        );

        // A driver that does not wait: nothing counted, nothing logged.
        std::fs::remove_file(&read_reply).unwrap();
        let room = cycle(&mut runtime);
        assert_eq!((room.read_wait_ms, room.read_not_ready), (0, 0));
        assert_eq!(lines(), 4);
    }

    /// A stale retry saves one redacted structural copy of the stale
    /// dump under `state/stale-dumps/`, named by time and room slug, with no
    /// message text, sender or room title in it; the newest 20 are kept.
    #[test]
    fn a_stale_retry_saves_a_structural_copy_without_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, mut client, driver) = native_rig(dir, &[BUDDY]);
        client.stale_retry_delay = Duration::ZERO;
        let copies = dir.join("stale-dumps");
        std::fs::create_dir_all(&copies).unwrap();
        for n in 0..25 {
            std::fs::write(
                copies.join(format!("20000101-000000-{n:03}-old.json")),
                "{}",
            )
            .unwrap();
        }
        // A sender, a body, a time label and the room title, in rows that
        // mix framed and frameless: stale.
        std::fs::write(
            format!("{}.read.{BUDDY}.once", driver.display()),
            r#"{"chat":"Sample Buddy","transcript":{"x":24,"y":391,"w":760,"h":692},
                "viewport_rows":2,"viewport_readable":1,
                "rows":[{"index":0,"frame":{"x":24,"y":400,"w":760,"h":64},"items":[
                  {"role":"AXStaticText","value":"Hana Seo","frame":{"x":80,"y":400,"w":100,"h":16}},
                  {"role":"AXTextArea","value":"Lunch at noon?","frame":{"x":80,"y":420,"w":240,"h":40}},
                  {"role":"AXStaticText","value":"6:52 PM","frame":{"x":330,"y":450,"w":60,"h":14}}]},
                 {"index":1,"items":[
                  {"role":"AXStaticText","value":"Sample Buddy","frame":{"x":80,"y":470,"w":100,"h":16}}]}]}"#,
        )
        .unwrap();

        let report = native_cycle(dir, &config, &client, &[]);
        let room = &report.rooms[0];
        assert_eq!(
            (room.stale_retries, room.native_failures),
            (1, 0),
            "{room:?}"
        );
        let mut names: Vec<String> = std::fs::read_dir(&copies)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 20, "{names:?}");
        let newest = names.last().unwrap();
        assert!(
            newest.ends_with(&format!("-{}.json", room.slug)),
            "{newest}"
        );
        let saved = std::fs::read_to_string(copies.join(newest)).unwrap();
        for secret in [
            "Hana Seo",
            "Lunch at noon?",
            "6:52 PM",
            "Sample Buddy",
            BUDDY,
        ] {
            assert!(!saved.contains(secret), "{secret} in {saved}");
        }
        let copy: serde_json::Value = serde_json::from_str(&saved).unwrap();
        // Only the first dump: the retry's was healthy.
        assert_eq!(copy["dumps"].as_array().unwrap().len(), 1);
        let first = &copy["dumps"][0];
        assert_eq!(first["dump"], "first");
        assert_eq!(first["stale"], true);
        assert_eq!(first["viewport_readable"], 1);
        assert_eq!(first["rows"][0]["items"][1]["text_len"], 14);
        assert_eq!(first["rows"][0]["items"][2]["time_or_date"], true);
    }

    /// A slug that is not `[a-z0-9-]+` never names a copy's file;
    /// nothing is written (the caller logs the refusal, the read goes on).
    #[test]
    fn a_stale_dump_copy_is_not_saved_under_an_unsafe_slug() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        for slug in ["../x", "", "Room", "a/b"] {
            let err = save_stale_dumps(&state_dir, slug, &[serde_json::json!({})]).unwrap_err();
            assert!(err.contains("slug"), "{err}");
        }
        assert!(!state_dir.exists());
        save_stale_dumps(&state_dir, "sample-buddy-2", &[serde_json::json!({})]).unwrap();
        assert_eq!(
            std::fs::read_dir(state_dir.join("stale-dumps"))
                .unwrap()
                .count(),
            1
        );
    }

    /// In daily mode a run blocked between rooms is retried the same
    /// day; re-reading a failing room then does not count it twice. A clean
    /// read still resets it.
    #[test]
    fn a_daily_retry_counts_a_failing_room_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
        config.schedule = Some(crate::config::ScheduleConfig::default());
        set_open_reply(&driver, BUDDY, Some(REFUSED));
        for _ in 0..2 {
            let report = native_cycle(dir, &config, &client, &[]);
            assert_eq!(report.rooms[0].native_failures, 1);
        }
        assert_eq!(heartbeat_failing(&config, dir)[0]["count"], 1);
        set_open_reply(&driver, BUDDY, None);
        native_cycle(dir, &config, &client, &[]);
        assert_eq!(heartbeat_failing(&config, dir), serde_json::json!([]));
    }

    /// A room with a kind surfaces every failure as itself for the
    /// cycle: there is no reader that opens by title alone any more.
    #[test]
    fn a_room_with_a_kind_surfaces_every_failure_for_the_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
        config.chats[0].kind = Some(crate::config::RoomKind::Direct);
        set_open_reply(
            &driver,
            BUDDY,
            Some(r#"{"error":"[WINDOW_NOT_READY] chat window for 'Sample Buddy' did not open"}"#),
        );
        let report = native_cycle(dir, &config, &client, &[]);
        let room = &report.rooms[0];
        assert!(
            room.error.as_deref().unwrap().contains("WINDOW_NOT_READY"),
            "{room:?}"
        );
        assert_eq!(room.native_failures, 1);
        assert_eq!(heartbeat_failing(&config, dir)[0]["count"], 1);
        assert!(!driver_args(&driver)
            .iter()
            .any(|line| line.starts_with("read")));
    }

    /// A manual run updates only the rooms it read; a room that is no
    /// longer managed leaves `rooms_failing`.
    #[test]
    fn a_manual_run_updates_only_the_rooms_it_read() {
        const CLUB: &str = "Garden Club";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[BUDDY, CLUB]);
        config.chats[1].kind = Some(crate::config::RoomKind::Group);
        let mut seeded = RoomsFailing::default();
        let refused = Err((kakao::BlockerCause::RefusedOther, String::new()));
        seeded.record("no-longer-managed", refused, "earlier", &state::now_local());
        seeded.record("no-longer-managed", Ok(1), "earlier", &state::now_local());
        assert_eq!(seeded.resolved.len(), 1);
        seeded.save(dir).unwrap();
        set_open_reply(&driver, BUDDY, Some(REFUSED));
        set_open_reply(&driver, CLUB, Some(REFUSED));
        let report = native_cycle(dir, &config, &client, &[]);
        let slugs: Vec<String> = report.rooms.iter().map(|room| room.slug.clone()).collect();
        assert_eq!(RoomsFailing::load(dir).rooms.len(), 2);

        set_open_reply(&driver, BUDDY, None);
        set_open_reply(&driver, CLUB, None);
        native_cycle(dir, &config, &client, &[CLUB]);
        let failing = RoomsFailing::load(dir);
        assert_eq!(failing.rooms.get(&slugs[0]).map(|room| room.count), Some(1));
        assert_eq!(failing.rooms.get(&slugs[1]), None);
        assert_eq!(failing.rooms.len(), 1);
        // The configured kind reaches the driver; a room without one opens
        // by title alone.
        let args = std::fs::read_to_string(driver.with_extension("args")).unwrap();
        assert!(args.contains("open Garden Club --kind group\n"), "{args}");
        assert!(args.contains("open Sample Buddy\n"), "{args}");
    }

    /// Blocked cycles retry after 1 minute
    /// doubling to 15, and a block is logged once per state, for the
    /// chats-tab guard and for a failed `resolve` alike, until a cycle (a
    /// manual one too) ends unblocked; the daily claim line is not repeated
    /// by retries.
    #[test]
    fn blocked_cycles_back_off_and_log_once_per_state() {
        let mut backoff = BlockBackoff::default();
        let delays: Vec<u64> = (0..7).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [60, 120, 240, 480, 900, 900, 900]);

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = native_rig(dir, &[BUDDY]);
        let mut runtime = RuntimeInfo::default();
        let mut backoff = BlockBackoff::default();
        let blocked_cycle = |runtime: &mut RuntimeInfo| {
            poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Err("missing main KakaoTalk window".to_string()),
                true,
                &mut |_| {},
                Some(Box::new(OneFileUi {
                    downloads: dir.to_path_buf(),
                })),
            )
        };
        for expected in [60, 120, 240] {
            let report = blocked_cycle(&mut runtime);
            assert!(report.collection_blocked);
            let delay = after_scheduled_cycle(&report, &mut backoff);
            assert_eq!(delay, Some(Duration::from_secs(expected)));
        }
        assert_eq!(
            log_count(dir, "collection blocked: missing main KakaoTalk window"),
            1
        );
        assert_eq!(
            log_count(dir, "chats-tab guard failed"),
            (GUARD_ATTEMPTS - 1) as usize
        );
        assert_eq!(runtime.errors.len(), 1);

        // A pre-claim resolve failure is another state: logged once, and it
        // keeps doubling the same backoff.
        let error = "agent-kakao-driver not installed";
        for expected in [480, 900] {
            let delay = blocked_before_cycle(error, &mut backoff, dir, &mut runtime);
            assert_eq!(delay, Duration::from_secs(expected));
        }
        assert_eq!(log_count(dir, &format!("collection blocked: {error}")), 1);

        // Retries in a block re-claim the day without repeating the line; a
        // new day's claim is logged.
        let today = jiff::civil::Date::new(2026, 10, 3).unwrap();
        let mut claim_logged = None;
        assert!(claim_line_due(&runtime, &mut claim_logged, today));
        assert!(!claim_line_due(&runtime, &mut claim_logged, today));
        assert!(claim_line_due(
            &runtime,
            &mut claim_logged,
            today.tomorrow().unwrap()
        ));

        // A manual run (pause ignored, its own rooms) that ends unblocked
        // ends the logged block too, so the next block is logged again.
        let report = poll_once_with_guard(
            &config,
            &select_rooms(&config, &[BUDDY.to_string()]).unwrap(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        );
        assert!(!report.collection_blocked);
        assert!(runtime.block_logged.is_none());
        assert_eq!(log_count(dir, "collection unblocked"), 1);
        assert!(claim_line_due(&runtime, &mut claim_logged, today));
        assert!(claim_line_due(&runtime, &mut claim_logged, today));
        let report = blocked_cycle(&mut runtime);
        assert_eq!(
            log_count(dir, "collection blocked: missing main KakaoTalk window"),
            2
        );
        // Only a scheduled cycle that ran unblocked resets the backoff.
        assert_eq!(
            after_scheduled_cycle(&report, &mut backoff),
            Some(BLOCK_RETRY_MAX)
        );
        let report = native_cycle(dir, &config, &client, &[]);
        assert_eq!(after_scheduled_cycle(&report, &mut backoff), None);
        let report = blocked_cycle(&mut runtime);
        assert_eq!(
            after_scheduled_cycle(&report, &mut backoff),
            Some(BLOCK_RETRY_MIN)
        );
    }

    /// A missing driver blocks the scheduled run before the daily
    /// claim — the day is never consumed — with the block backoff and
    /// one log line per state, and `kakao.ready` false, as the loop's
    /// resolve-error arm does it.
    #[test]
    fn a_missing_driver_blocks_before_the_claim_with_backoff_and_once_per_state_logging() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let today = state::now_local().date();
        let error =
            kakao::KakaoError::MissingBinary(format!("{} not installed", kakao::ENGINE_NATIVE))
                .to_string();
        assert_eq!(error, "agent-kakao-driver not installed");
        let mut backoff = BlockBackoff::default();
        let mut runtime = RuntimeInfo::default();
        for expected in [60, 120, 240] {
            // What the loop's resolve-error arm does.
            runtime.kakao_ready = Some(false);
            runtime.kakao_detail = Some(error.clone());
            let delay = blocked_before_cycle(&error, &mut backoff, dir, &mut runtime);
            assert_eq!(delay, Duration::from_secs(expected));
            assert!(!state::is_daily_claimed(dir, today));
        }
        assert_eq!(log_count(dir, &format!("collection blocked: {error}")), 1);
        assert_eq!(runtime.kakao_ready, Some(false));
        assert!(
            state::claim_daily_run(dir, today).unwrap(),
            "the blocked day was never consumed"
        );
    }

    // -----------------------------------------------------------------
    // The driver's `status` at cycle start

    fn set_status_reply(driver: &Path, reply: &str) {
        std::fs::write(driver.with_extension("status"), reply).unwrap();
    }

    fn heartbeat(config: &Config, dir: &Path, runtime: &RuntimeInfo) -> serde_json::Value {
        state::write_heartbeat(config, dir, runtime).unwrap();
        let raw = std::fs::read_to_string(config.sync_root().join("status/relay.json")).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    /// One cycle over every managed room with `guard` as the chats-tab
    /// guard, files off.
    fn guarded_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        runtime: &mut RuntimeInfo,
        guard: &mut dyn FnMut(bool) -> Result<bool, String>,
    ) -> CycleReport {
        poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            guard,
            true,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        )
    }

    #[test]
    fn no_managed_rooms_skips_driver_probe_and_chat_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[]);
        let mut runtime = RuntimeInfo::default();
        let mut guard_calls = 0;

        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| {
                guard_calls += 1;
                Ok(false)
            },
            true,
            &mut |_| {},
            None,
        );

        assert!(report.rooms.is_empty());
        assert!(!report.collection_blocked);
        assert_eq!(guard_calls, 0);
        assert!(
            driver_args(&driver).is_empty(),
            "driver must not be launched"
        );
        assert!(!driver.with_extension("chats.n").exists());
    }

    /// KakaoTalk not running after the launch, a failed or
    /// unreadable `status`, `locked` true and `logged_in` false each block
    /// before any room is opened, leave the daily run to be released, and
    /// publish `ready` false. So does an ungranted driver.
    #[test]
    fn each_blocking_status_blocks_and_releases_the_daily_claim() {
        let cases = [
            (
                r#"{"ok":true,"granted":true,"running":false,"launched":true,"main_window":false}"#,
                "KakaoTalk is not running after launch",
            ),
            (
                r#"{"error":"cannot read the KakaoTalk windows"}"#,
                "agent-kakao-driver status: cannot read the KakaoTalk windows",
            ),
            ("not json", "agent-kakao-driver status: bad reply"),
            (
                r#"{"ok":true,"granted":true,"running":true,"main_window":true,"chat_ui":false,"locked":true}"#,
                "KakaoTalk is locked",
            ),
            (
                r#"{"ok":true,"granted":true,"running":true,"main_window":true,"chat_ui":false,"logged_in":false}"#,
                "KakaoTalk shows its login form",
            ),
            (
                r#"{"ok":true,"granted":false}"#,
                "agent-kakao-driver is not granted Accessibility",
            ),
        ];
        for (reply, reason) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
            config.schedule = Some(crate::config::ScheduleConfig::default());
            set_status_reply(&driver, reply);
            let today = state::now_local().date();
            assert!(state::claim_daily_run(dir, today).unwrap());
            let mut runtime = RuntimeInfo::default();

            let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));

            assert!(report.collection_blocked, "{reply}");
            assert!(report.rooms.is_empty(), "{reply}");
            assert_eq!(
                driver_args(&driver),
                vec![format!(
                    "status --snapshot-dir {}",
                    dir.join("snapshots").display()
                )],
                "{reply}"
            );
            assert!(should_unclaim_interrupted_daily(&config, &report, dir));
            assert!(state::unclaim_daily_run(dir, today));
            assert_eq!(
                log_count(dir, &format!("collection blocked: {reason}")),
                1,
                "{reply}"
            );
            let beat = heartbeat(&config, dir, &runtime);
            assert_eq!(beat["kakao"]["ready"], false, "{reply}");
            assert!(
                beat["kakao"]["detail"]
                    .as_str()
                    .unwrap()
                    .starts_with(reason),
                "{beat}"
            );
            assert!(!send_queue_due(&config, &runtime, false, false, None));
        }
    }

    fn cycle_record(config: &Config) -> cycle_record::CycleRecord {
        let path = cycle_record::record_path(&config.sync_root());
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// One cycle as `run_cycle` publishes it, with a stand-in guard.
    fn recorded_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        runtime: &mut RuntimeInfo,
        guard: &mut dyn FnMut(bool) -> Result<bool, String>,
    ) -> CycleEntry {
        let report = guarded_cycle(dir, config, client, runtime, guard);
        publish_cycle_record(config, dir, runtime, false, &report);
        cycle_record(config).last_ended
    }

    /// (outcome, rooms read, rooms failed, new messages)
    fn summary(entry: &CycleEntry) -> (CycleOutcome, usize, usize, usize) {
        (
            entry.outcome,
            entry.rooms_read,
            entry.rooms_failed,
            entry.new_messages,
        )
    }

    /// Completed with and without news, blocked before the first room,
    /// and no managed rooms. Blocked retries never replace the news, in this
    /// process or after a restart.
    #[test]
    fn the_cycle_record_keeps_the_news_through_blocked_retries_and_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _driver) = native_rig(dir, &[BUDDY]);
        let mut runtime = RuntimeInfo::default();
        let mut free = |_: bool| Ok(false);
        let mut stuck = |_: bool| Err("no main window".to_string());

        let news = recorded_cycle(dir, &config, &client, &mut runtime, &mut free);
        assert_eq!(summary(&news), (CycleOutcome::Completed, 1, 0, 3));
        assert_eq!(cycle_record(&config).last_with_news.as_ref(), Some(&news));

        let mut ids = vec![news.cycle_id.clone()];
        for _ in 0..3 {
            let entry = recorded_cycle(dir, &config, &client, &mut runtime, &mut stuck);
            assert_eq!(summary(&entry), (CycleOutcome::Blocked, 0, 0, 0));
            assert_eq!(cycle_record(&config).last_with_news.as_ref(), Some(&news));
            ids.push(entry.cycle_id);
        }

        let mut restarted = RuntimeInfo::default();
        let quiet = recorded_cycle(dir, &config, &client, &mut restarted, &mut free);
        assert_eq!(summary(&quiet), (CycleOutcome::Completed, 1, 0, 0));
        ids.push(quiet.cycle_id);
        config.chats.clear();
        let empty = recorded_cycle(dir, &config, &client, &mut restarted, &mut free);
        assert_eq!(summary(&empty), (CycleOutcome::Completed, 0, 0, 0));
        ids.push(empty.cycle_id);
        assert_eq!(cycle_record(&config).last_with_news, Some(news));

        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
    }

    /// A cycle blocked or paused after it filed messages is news
    /// with its real outcome, a pause lifted before the cycle ended included.
    #[test]
    fn a_cycle_stopped_after_filing_messages_is_news_with_its_outcome() {
        for paused in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, _driver) = native_rig(dir, &[BUDDY, "Second Room"]);
            let mut calls = 0;
            // The guard runs at the cycle start, then before each room.
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut RuntimeInfo::default(),
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| {
                    calls += 1;
                    if !paused && calls > 2 {
                        Err("no main window".to_string())
                    } else {
                        Ok(false)
                    }
                },
                true,
                &mut |_| {
                    if paused {
                        state::set_paused(dir, true).unwrap();
                    }
                },
                Some(Box::new(OneFileUi {
                    downloads: dir.to_path_buf(),
                })),
            );
            state::set_paused(dir, false).unwrap();
            // Resume can arrive before the scheduler decides whether to keep the claim.
            assert_eq!(report.paused, paused);
            assert!(should_unclaim_interrupted_daily(&config, &report, dir));
            publish_cycle_record(&config, dir, &mut RuntimeInfo::default(), false, &report);

            let record = cycle_record(&config);
            let outcome = if paused {
                CycleOutcome::Paused
            } else {
                CycleOutcome::Blocked
            };
            assert_eq!(summary(&record.last_ended), (outcome, 1, 0, 3));
            assert_eq!(record.last_with_news, Some(record.last_ended));
        }
    }

    #[test]
    fn a_cycle_paused_before_the_first_room_is_recorded_as_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _driver) = native_rig(dir, &[BUDDY]);
        state::set_paused(dir, true).unwrap();
        let mut runtime = RuntimeInfo::default();
        let entry = recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert_eq!(summary(&entry), (CycleOutcome::Paused, 0, 0, 0));
        assert_eq!(cycle_record(&config).last_with_news, None);
    }

    /// Run one cycle on the given day of December as `run_cycle` does.
    fn december_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        runtime: &mut RuntimeInfo,
        date: i8,
        kind: &'static str,
        blocked: bool,
    ) -> CycleReport {
        TEST_TODAY.with(|today| today.set(jiff::civil::Date::new(2026, 12, date).ok()));
        runtime.cycle_kind = Some(kind);
        let report = guarded_cycle(dir, config, client, runtime, &mut |_| {
            if blocked {
                Err("no main window".to_string())
            } else {
                Ok(false)
            }
        });
        publish_cycle_record(config, dir, runtime, kind == "manual", &report);
        report
    }

    /// An escalation whose save failed is not announced; the next
    /// failed night announces it.
    #[test]
    fn a_failed_save_leaves_the_escalation_for_the_next_night() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut failing = RoomsFailing::default();
        let fail = |failing: &mut RoomsFailing, night: &str| {
            let outcome = Err((kakao::BlockerCause::RefusedOther, "refused".to_string()));
            record_failing(
                failing,
                "garden-club",
                outcome,
                night,
                Some(night),
                dir,
                &state::now_local(),
            );
        };
        fail(&mut failing, "2026-12-01");
        fail(&mut failing, "2026-12-02");
        // A directory in the file's place fails the replace.
        let path = dir.join("rooms-failing.json");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        fail(&mut failing, "2026-12-03");
        assert_eq!(log_count(dir, "escalated "), 0);
        assert_eq!(log_count(dir, "cannot persist room failure counts"), 1);

        std::fs::remove_dir(&path).unwrap();
        fail(&mut failing, "2026-12-04");
        assert_eq!(log_count(dir, "escalated garden-club: failed 4 nights"), 1);
        let saved = RoomsFailing::load(dir);
        assert!(saved.rooms["garden-club"].escalated_at.is_some());
        fail(&mut failing, "2026-12-05");
        assert_eq!(log_count(dir, "escalated "), 1);
    }

    /// Scheduled cycles only, and the summary knows what was filed.
    #[test]
    fn only_scheduled_cycles_enter_the_night_history() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _driver) = native_rig(dir, &[BUDDY]);
        let mut runtime = RuntimeInfo::default();
        let mut manual = december_cycle(dir, &config, &client, &mut runtime, 1, "manual", false);
        assert!(manual.new_messages > 0);
        assert!(cycle_record::nights(dir).unwrap().is_empty());
        let summary = runtime.last_cycle_summary.as_ref().unwrap();
        assert_eq!(summary.new_messages, manual.new_messages);
        let beat = serde_json::to_value(summary).unwrap();
        assert!(
            beat.get("new_messages").is_none(),
            "the heartbeat keeps its shape"
        );
        december_cycle(dir, &config, &client, &mut runtime, 1, "scheduled", false);
        let history = cycle_record::nights(dir).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].peak_rooms_truncated, Some(0));
        manual.rooms[0].truncated = true;
        publish_cycle_record(&config, dir, &mut runtime, true, &manual);
        assert_eq!(cycle_record::nights(dir).unwrap(), history);
        publish_cycle_record(&config, dir, &mut runtime, false, &manual);
        assert_eq!(
            cycle_record::nights(dir).unwrap()[0].peak_rooms_truncated,
            Some(1)
        );
        assert_eq!(runtime.last_cycle_summary.unwrap().rooms_truncated, 1);
    }

    /// Scheduled failures only, a blocked night left out, one log line
    /// across a restart, and the summary of the last cycle that tried a room.
    #[test]
    fn a_room_failing_three_nights_is_escalated_once_and_summarised() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY, PAL]);
        set_open_reply(&driver, BUDDY, Some(REFUSED));
        let mut runtime = RuntimeInfo::default();
        let slug = build_slug_map(&config, &config.sync_root()).unwrap()[BUDDY].clone();
        let nights = || RoomsFailing::load(dir).rooms[&slug].nights;

        december_cycle(dir, &config, &client, &mut runtime, 1, "scheduled", false);
        december_cycle(dir, &config, &client, &mut runtime, 1, "manual", false);
        december_cycle(dir, &config, &client, &mut runtime, 2, "scheduled", false);
        assert_eq!(nights(), Some(2));
        let summary = runtime.last_cycle_summary.clone().unwrap();
        december_cycle(dir, &config, &client, &mut runtime, 3, "scheduled", true);
        assert_eq!(nights(), Some(2));
        assert_eq!(runtime.last_cycle_summary, Some(summary.clone()));
        assert_eq!((summary.rooms_read, summary.rooms_failed), (1, 1));
        assert_eq!(summary.rooms_truncated, 0);
        assert_eq!(
            serde_json::to_value(&summary.causes).unwrap(),
            serde_json::json!({ "refused_other": 1 })
        );
        assert_eq!(log_count(dir, "escalated "), 0);

        let mut restarted = RuntimeInfo::default();
        for date in [4, 5] {
            december_cycle(
                dir,
                &config,
                &client,
                &mut restarted,
                date,
                "scheduled",
                false,
            );
            assert_eq!(
                log_count(dir, &format!("escalated {slug}: failed 3 nights")),
                1
            );
        }
        assert_eq!(log_count(dir, "escalated "), 1);
        let beat = heartbeat(&config, dir, &restarted);
        assert_eq!(beat["last_cycle_summary"]["rooms_failed"], 1);
        assert_eq!(beat["last_cycle_summary"]["outcome"], "completed");

        set_open_reply(&driver, BUDDY, None);
        december_cycle(dir, &config, &client, &mut restarted, 6, "scheduled", false);
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        assert!(restarted.last_cycle_summary.unwrap().causes.is_empty());
    }

    /// Turned off for a cycle and on again, a room keeps its slug, its
    /// ring and its mark, and files nothing twice.
    #[test]
    fn a_room_turned_off_and_on_again_files_nothing_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _driver) = native_rig(dir, &[BUDDY, PAL]);
        let mut runtime = RuntimeInfo::default();
        let mut cycle = |config: &Config, date| {
            december_cycle(dir, config, &client, &mut runtime, date, "scheduled", false)
        };
        assert_eq!(cycle(&config, 1).new_messages, 6);
        let slugs = build_slug_map(&config, &config.sync_root());
        let store = DedupeStore::load(dir).unwrap();
        config.chats[0].enabled = false;
        assert_eq!(cycle(&config, 2).rooms.len(), 1);
        let after = DedupeStore::load(dir).unwrap();
        assert_eq!(after.rings[BUDDY], store.rings[BUDDY]);
        assert_eq!(after.high_water[BUDDY], store.high_water[BUDDY]);
        config.chats[0].enabled = true;
        let report = cycle(&config, 3);
        assert_eq!((report.rooms.len(), report.new_messages), (2, 0));
        assert_eq!(
            build_slug_map(&config, &config.sync_root()).unwrap(),
            slugs.unwrap()
        );
    }

    /// An unreadable manifest defers every room's files pass; it is one
    /// runtime error for the cycle, in its summary, and gone once readable.
    #[test]
    fn an_unreadable_manifest_is_one_runtime_error_for_the_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _downloads) = dialog_rig(dir, &[BUDDY, PAL]);
        let manifest = config.sync_root().join("media/captured.jsonl");
        std::fs::create_dir_all(&manifest).unwrap();
        // An older ring, still to be seeded from the manifest.
        std::fs::write(dir.join("files.json"), r#"{"rings":{}}"#).unwrap();
        let mut runtime = RuntimeInfo::default();
        let deferred = |runtime: &RuntimeInfo| {
            let summary = runtime.last_cycle_summary.as_ref().unwrap();
            assert_eq!(summary.rooms_read, 2);
            summary.files_deferred.clone()
        };
        let errors = |runtime: &RuntimeInfo| {
            let lines = runtime.errors.iter();
            lines.filter(|line| line.contains("no file saved")).count()
        };
        december_cycle(dir, &config, &client, &mut runtime, 1, "scheduled", false);
        assert_eq!(errors(&runtime), 1, "{:?}", runtime.errors);
        assert!(deferred(&runtime).unwrap().contains("manifest"));

        std::fs::remove_dir(&manifest).unwrap();
        december_cycle(dir, &config, &client, &mut runtime, 2, "scheduled", false);
        assert_eq!(errors(&runtime), 1, "{:?}", runtime.errors);
        assert_eq!(deferred(&runtime), None);
    }

    /// A cycle record that cannot be written changes nothing else.
    #[test]
    fn a_failed_record_write_changes_no_claim_dedupe_or_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _driver) = native_rig(dir, &[BUDDY]);
        let today = state::now_local().date();
        assert!(state::claim_daily_run(dir, today).unwrap());
        // A directory in the record's place fails the replace.
        std::fs::create_dir(cycle_record::record_path(&config.sync_root())).unwrap();
        let mut runtime = RuntimeInfo::default();
        let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        let dedupe = std::fs::read(dir.join("dedupe.json")).unwrap();

        publish_cycle_record(&config, dir, &mut runtime, false, &report);

        assert_eq!(log_count(dir, "cannot publish the cycle record"), 1);
        assert_eq!(std::fs::read(dir.join("dedupe.json")).unwrap(), dedupe);
        assert!(state::is_daily_claimed(dir, today));
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));
        assert_eq!(runtime.last_error, None);
    }

    #[test]
    fn manual_start_failure_keeps_its_id_across_schedule_refresh_and_success() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _client, _driver) = native_rig(dir, &["A"]);
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        assert!(runtime
            .write()
            .unwrap()
            .queue_manual("first".into(), vec!["A".into()]));
        refresh_runtime_now(&config, dir, &runtime);
        run_pending_manual(&config, dir, &runtime, |_| {
            let mut rt = runtime.write().unwrap();
            assert!(rt.cycle_in_progress && rt.pending_manual.is_none());
            assert_eq!(
                rt.manual_active.as_ref().unwrap().state,
                ManualState::Running
            );
            assert!(!rt.queue_manual("second".into(), vec!["A".into()]));
            Err("driver missing".into())
        });
        assert!(!cycle_record::record_path(&config.sync_root()).exists());
        {
            let mut rt = runtime.write().unwrap();
            assert!(!rt.cycle_in_progress && rt.manual_active.is_none());
            rt.push_error("unrelated".into());
            let scheduled = CycleReport {
                rooms: vec![RoomCycleCount::default()],
                ..Default::default()
            };
            publish_cycle_record(&config, dir, &mut rt, false, &scheduled);
            let op = rt.last_manual.as_ref().unwrap();
            assert_eq!(op.id, "first");
            assert_eq!(op.state, ManualState::FailedToStart);
            assert_eq!((op.selected, op.attempted, op.failed), (1, 0, 0));
            assert_eq!(op.error.as_deref(), Some("driver missing"));
            assert!(op.cycle_id.is_none());
            assert!(rt.queue_manual("third".into(), vec!["removed".into()]));
            assert_eq!(rt.last_manual.as_ref().unwrap().id, "first");
        }
        run_pending_manual(&config, dir, &runtime, |_| panic!("selection must fail"));
        let rt = runtime.read().unwrap();
        let op = rt.last_manual.as_ref().unwrap();
        assert_eq!(op.id, "third");
        assert_eq!(op.state, ManualState::FailedToStart);
        assert_eq!(op.attempted, 0);
    }

    #[test]
    fn manual_start_requires_a_cycle_outcome_and_never_consumes_the_next_request() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _, _) = native_rig(dir, &["A"]);
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        let queue = |id: &str| {
            assert!(runtime
                .write()
                .unwrap()
                .queue_manual(id.into(), vec!["A".into()]))
        };
        queue("no-cycle");
        run_pending_manual(&config, dir, &runtime, |_| Ok(()));
        assert_eq!(
            runtime.read().unwrap().last_manual.as_ref().unwrap().state,
            ManualState::FailedToStart
        );
        queue("finished");
        run_pending_manual(&config, dir, &runtime, |_| {
            let report = CycleReport {
                rooms: vec![RoomCycleCount::default()],
                ..Default::default()
            };
            publish_cycle_record(&config, dir, &mut runtime.write().unwrap(), true, &report);
            mark_cycle_finished(&runtime);
            queue("next");
            Ok(())
        });
        let rt = runtime.read().unwrap();
        assert_eq!(
            rt.last_manual.as_ref().unwrap().state,
            ManualState::Completed
        );
        assert_eq!(rt.manual_active.as_ref().unwrap().id, "next");
    }

    #[test]
    fn manual_block_reports_the_current_dedupe_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        std::fs::create_dir(dir.join("dedupe.json")).unwrap();
        let mut rt = RuntimeInfo {
            kakao_detail: Some("previous driver block".into()),
            ..Default::default()
        };
        assert!(rt.queue_manual("blocked".into(), vec![BUDDY.into()]));
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(rt));
        run_pending_manual(&config, dir, &runtime, |rooms| {
            run_manual_cycle(&config, rooms, &client, dir, &runtime);
            Ok(())
        });
        let rt = runtime.read().unwrap();
        let op = rt.last_manual.as_ref().unwrap();
        assert_eq!(op.state, ManualState::Blocked);
        assert!(rt.manual_active.is_none() && !rt.cycle_in_progress);
        assert!(driver_args(&driver).is_empty());
        assert!(rt
            .collection_error
            .as_deref()
            .unwrap()
            .contains("dedupe.json"));
        assert_eq!(op.error, rt.collection_error);
    }

    #[test]
    fn manual_collection_lock_refusal_ends_the_operation_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        let _held = state::collection_lock(dir).unwrap();
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        assert!(runtime
            .write()
            .unwrap()
            .queue_manual("busy".into(), vec![BUDDY.into()]));
        run_pending_manual(&config, dir, &runtime, |rooms| {
            run_manual_cycle(&config, rooms, &client, dir, &runtime);
            Ok(())
        });
        let rt = runtime.read().unwrap();
        let op = rt.last_manual.as_ref().unwrap();
        assert_eq!(op.id, "busy");
        assert_eq!(op.state, ManualState::FailedToStart);
        assert!(rt.manual_active.is_none() && !rt.cycle_in_progress);
        assert!(op.cycle_id.is_none() && !cycle_record::record_path(&config.sync_root()).exists());
        assert!(driver_args(&driver).is_empty());
    }

    #[test]
    fn manual_result_links_the_actual_cycle_even_when_blocked_before_any_room() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _client, _driver) = native_rig(dir, &["A", "B"]);
        let mut rt = RuntimeInfo::default();
        for (outcome, attempted, failed) in [
            (ManualState::Completed, 2, 0),
            (ManualState::Partial, 2, 1),
            (ManualState::Blocked, 0, 0),
        ] {
            let id = format!("{outcome:?}");
            assert!(rt.queue_manual(id.clone(), vec!["A".into(), "B".into()]));
            take_pending_manual(&mut rt).unwrap();
            let mut report = CycleReport::default();
            if outcome == ManualState::Blocked {
                driver_blocked(&mut report, &mut rt, dir, "driver locked".into());
            } else {
                report.rooms = vec![RoomCycleCount::default(); attempted];
                if failed > 0 {
                    report.rooms[0].error = Some("read failed".into());
                }
            }
            publish_cycle_record(&config, dir, &mut rt, true, &report);
            rt.cycle_in_progress = false;
            assert!(rt.manual_active.is_none());
            let op = rt.last_manual.as_ref().unwrap();
            assert_eq!(op.id, id);
            assert_eq!(op.state, outcome);
            if outcome == ManualState::Blocked {
                assert_eq!(op.error.as_deref(), Some("driver locked"));
            }
            assert_eq!(
                (op.selected, op.attempted, op.failed),
                (2, attempted, failed)
            );
            assert_eq!(op.cycle_id, Some(cycle_record(&config).last_ended.cycle_id));
        }
    }

    /// Only a cycle that started is recorded: the bookkeeping `run_loop` does
    /// around an attempt that never starts one writes nothing.
    #[test]
    fn an_attempt_that_starts_no_cycle_writes_no_record() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _client, _driver) = native_rig(dir, &[BUDDY]);
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        mark_cycle_started(&config, &runtime, "manual");
        assert!(select_rooms(&config, &["Unmanaged".to_string()]).is_err());
        mark_cycle_finished(&runtime);
        blocked_before_cycle(
            "driver not installed",
            &mut BlockBackoff::default(),
            dir,
            &mut runtime.write().unwrap(),
        );
        refresh_runtime_now(&config, dir, &runtime);
        assert!(!cycle_record::record_path(&config.sync_root()).exists());
    }

    /// A blocking `status` still blocks a cycle with a managed room.
    #[test]
    fn a_blocking_status_blocks_with_a_managed_room() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        set_status_reply(
            &driver,
            r#"{"ok":true,"granted":true,"running":false,"launched":true}"#,
        );
        let mut runtime = RuntimeInfo::default();
        let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert!(report.collection_blocked);
        assert_eq!(
            runtime.block_logged.as_deref(),
            Some("KakaoTalk is not running after launch")
        );
        assert_eq!(log_count(dir, "collection unblocked"), 0);
        // Published as what it was, not as an empty completed cycle.
        publish_cycle_record(&config, dir, &mut runtime, false, &report);
        let ended = cycle_record(&config).last_ended;
        assert_eq!(summary(&ended), (CycleOutcome::Blocked, 0, 0, 0));
    }

    /// A driver too old to have `status` and null fields never
    /// block. `kakao.ready` is null for them (no main window included),
    /// false on a positively absent chat UI (still not blocking), and true
    /// on the normal one.
    #[test]
    fn unknown_states_do_not_block() {
        let null = serde_json::Value::Null;
        let cases: [(&str, serde_json::Value, &str); 5] = [
            // What an older driver prints for `status`.
            (
                r#"{"error":"unknown command \"status\"; expected rows, press-save, scroll-bottom, page-up, close, close-strays, tab, press-chats, open, read, chats or check"}"#,
                null.clone(),
                "agent-kakao-driver has no status command; update it",
            ),
            (
                r#"{"ok":true,"granted":true,"running":true,"launched":false,"main_window":false,"chat_ui":null,"logged_in":null,"locked":null,"snapshot":null}"#,
                null.clone(),
                "running, no main window",
            ),
            (
                r#"{"ok":true,"granted":true,"running":true,"launched":false,"main_window":true,"chat_ui":false,"logged_in":null,"locked":null,"snapshot":"snapshots/status-1.json"}"#,
                false.into(),
                "running, main window without the chat UI, snapshot snapshots/status-1.json",
            ),
            (READY_STATUS, true.into(), "running, chat UI"),
            (
                r#"{"ok":true,"granted":true,"running":true,"launched":true,"main_window":true,"chat_ui":true,"logged_in":true,"locked":false,"snapshot":null}"#,
                true.into(),
                "launched, chat UI",
            ),
        ];
        for (reply, ready, detail) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &[BUDDY]);
            set_status_reply(&driver, reply);
            let mut runtime = RuntimeInfo::default();

            let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));

            assert!(!report.collection_blocked, "{detail}");
            assert_eq!(report.rooms.len(), 1, "{detail}");
            assert!(report.rooms[0].error.is_none(), "{:?}", report.rooms[0]);
            let beat = heartbeat(&config, dir, &runtime);
            assert_eq!(beat["kakao"]["ready"], ready, "{detail}");
            assert_eq!(beat["kakao"]["detail"], detail);
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[BUDDY]);
        let mut runtime = RuntimeInfo::default();
        let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| {
            Err("missing main KakaoTalk window".to_string())
        });
        assert!(report.collection_blocked);
        let beat = heartbeat(&config, dir, &runtime);
        assert_eq!(beat["kakao"]["ready"], false);
        assert_eq!(beat["kakao"]["detail"], "missing main KakaoTalk window");
        assert_eq!(
            beat["kakao"]["driver"],
            driver.display().to_string().as_str()
        );
    }

    #[test]
    fn manual_state_failures_neither_set_nor_clear_the_send_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            send: crate::config::SendConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut runtime = RuntimeInfo {
            cycle_kind: Some("manual"),
            ..Default::default()
        };
        for _ in 0..2 {
            assert!(state_blocked(dir, &mut runtime, "read failure").collection_blocked);
            assert!(send_queue_due(&config, &runtime, false, false, None));
        }
        assert_eq!(log_count(dir, "collection blocked: read failure"), 2);
        runtime.cycle_kind = Some("scheduled");
        for _ in 0..2 {
            state_blocked(dir, &mut runtime, "backup failure");
        }
        assert_eq!(log_count(dir, "collection blocked: backup failure"), 1);
        note_block(dir, &mut runtime, "missing main KakaoTalk window");
        state_blocked(dir, &mut runtime, "lock failure");
        assert_eq!(
            runtime.block_logged.as_deref(),
            Some("missing main KakaoTalk window")
        );
        assert!(!send_queue_due(&config, &runtime, false, false, None));
    }

    #[test]
    fn lock_rechecks_rename_and_config_before_manual_and_scheduled_collection() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &["Previous"]);
        let path = dir.join("config.yaml");
        config.save(&path).unwrap();
        let snapshot = Config::load(&path).unwrap();
        let mut renamed = snapshot.clone();
        renamed.chats[0].name = "Current".into();
        renamed.save(&path).unwrap();
        for pending in [false, true] {
            if pending {
                std::fs::write(dir.join(crate::room_rename::JOURNAL), "{}").unwrap();
            }
            let rooms = snapshot.managed_chats();
            for cycle in [Cycle::Manual(&rooms, Some(&path)), Cycle::Scheduled(&path)] {
                let rt = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
                let report = run_cycle(&snapshot, &client, dir, &rt, cycle);
                assert!(report.collection_blocked && report.rooms.is_empty());
                let mut rt = rt.write().unwrap();
                let mut backoff = BlockBackoff::default();
                let why = rt.collection_error.clone().unwrap();
                if pending {
                    assert_eq!(why, crate::room_rename::BLOCK);
                    assert_eq!(rt.block_logged.as_deref(), Some(why.as_str()));
                } else {
                    assert!(why.contains("Config changed"));
                    std::fs::write(&path, "chats: [").unwrap();
                    assert!(load_config(&path, &mut backoff, dir, &mut rt).is_err());
                    assert_eq!(rt.collection_error.as_deref(), Some(why.as_str()));
                    renamed.save(&path).unwrap();
                }
                let loaded = load_config(&path, &mut backoff, dir, &mut rt).unwrap();
                assert_eq!(loaded.chats[0].name, "Current");
                assert_eq!(
                    rt.collection_error.as_deref(),
                    pending.then_some(crate::room_rename::BLOCK)
                );
                assert!(driver_args(&driver).is_empty());
                assert!(!dir.join("dedupe.json").exists());
            }
        }
    }

    #[test]
    fn idle_queue_recovers_after_a_blocked_manual_run_or_midnight() {
        for manual in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, driver) = native_rig(dir, &["Fixture"]);
            config.schedule = Some(crate::config::ScheduleConfig::default());
            config.timezone = Some(state::kst());
            config.send.enabled = true;
            let evening = jiff::civil::Date::new(2026, 8, 23)
                .unwrap()
                .at(23, 59, 0, 0)
                .to_zoned_datetime(state::kst())
                .unwrap();
            let when = if manual {
                assert!(state::claim_daily_run(dir, evening.date()).unwrap());
                evening
            } else {
                assert!(collection_due(&config, dir, &evening, None));
                jiff::civil::Date::new(2026, 8, 24)
                    .unwrap()
                    .at(0, 1, 0, 0)
                    .to_zoned_datetime(state::kst())
                    .unwrap()
            };
            let mut rt = RuntimeInfo {
                cycle_kind: Some(if manual { "manual" } else { "scheduled" }),
                ..Default::default()
            };
            let report = guarded_cycle(dir, &config, &client, &mut rt, &mut |_| {
                Err("temporary window block".into())
            });
            assert!(report.collection_blocked && report.rooms.is_empty());
            assert!(!collection_due(&config, dir, &when, None));
            let rt = std::sync::RwLock::new(rt);
            let mut recovery = IdleRecovery::default();
            let now = std::time::Instant::now();
            let due = || {
                send_queue_due(
                    &config,
                    &rt.read().unwrap(),
                    false,
                    state::is_paused(dir),
                    None,
                )
            };
            let calls = driver_args(&driver).len();
            let probe = || kakao::idle_ready(&driver, || panic!("ordinary reply"));
            recovery.check(dir, &rt, now, || panic!("wait for backoff"));
            assert!(!due());
            std::fs::write(
                driver.with_extension("probe"),
                r#"{"ok":true,"ready":false,"background_empty":false}"#,
            )
            .unwrap();
            recovery.check(dir, &rt, now + BLOCK_RETRY_MIN, probe);
            assert!(!due());
            let retry = now + BLOCK_RETRY_MIN * 3;
            recovery.check(dir, &rt, retry - Duration::from_secs(1), || {
                panic!("too soon")
            });
            std::fs::write(
                driver.with_extension("probe"),
                r#"{"ok":true,"ready":true,"background_empty":false}"#,
            )
            .unwrap();
            state::set_paused(dir, true).unwrap();
            recovery.check(dir, &rt, retry, || panic!("paused"));
            assert!(!due());
            state::set_paused(dir, false).unwrap();
            let journal = dir.join(crate::room_rename::JOURNAL);
            std::fs::write(&journal, "{}").unwrap();
            recovery.check(dir, &rt, retry, || panic!("rename pending"));
            assert!(!due());
            std::fs::remove_file(journal).unwrap();
            recovery.check(dir, &rt, retry, probe);
            assert!(due());
            assert_eq!(&driver_args(&driver)[calls..], ["probe", "probe"]);
            assert!(!dir.join("dedupe.json").exists());
        }
    }

    #[test]
    fn idle_queue_activation_requires_a_pending_send_and_a_checked_empty_background() {
        for case in [
            "ready",
            "empty",
            "off",
            "changed",
            "paused",
            "rename",
            "legacy",
            "unreadable",
            "still-empty",
            "pause-on-probe",
            "rename-on-probe",
            "pause-on-activation",
            "rename-on-activation",
            "export-clear",
            "export-open",
            "export-no-send",
            "invalid",
            "not-allowed",
            "done",
            "in-flight",
            "attachment",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, _, driver) = native_rig(dir, &["Fixture"]);
            config.send.enabled = case != "off";
            config.chats[0].send_allowed = case != "not-allowed";
            let settings = dir.join("config.yaml");
            config.save(&settings).unwrap();
            let config = Config::load(&settings).unwrap();
            if case == "changed" {
                let mut changed = config.clone();
                changed.send.enabled = false;
                changed.save(&settings).unwrap();
            }
            let pending = config.sync_root().join("outbox/pending/example.json");
            let request = match case {
                "invalid" => "{}",
                "attachment" => {
                    r#"{"schema":"kakao-send/v1","id":"example","chat":"Fixture","text":"sample","attachment":{}}"#
                }
                _ => {
                    r#"{"schema":"kakao-send/v1","id":"example","chat":"Fixture","text":"sample"}"#
                }
            };
            if case == "done" {
                std::fs::write(config.sync_root().join("outbox/done/example.json"), "{}").unwrap();
            }
            if case == "in-flight" {
                std::fs::create_dir(dir.join("send-inflight")).unwrap();
                std::fs::write(dir.join("send-inflight/example.json"), request).unwrap();
            }
            let have_request = !matches!(case, "empty" | "export-no-send");
            if case.starts_with("export-") {
                std::fs::create_dir(dir.join("exports")).unwrap();
                std::fs::write(dir.join("exports/example.pending"), "Example Room").unwrap();
                std::fs::write(
                    driver.with_extension("export-check.once"),
                    r#"{"background_empty":true}"#,
                )
                .unwrap();
                std::fs::write(
                    driver.with_extension("export-check"),
                    if case == "export-open" {
                        r#"{"clear":false}"#
                    } else {
                        r#"{"clear":true}"#
                    },
                )
                .unwrap();
            }
            if have_request {
                std::fs::write(&pending, request).unwrap();
                std::fs::File::open(&pending)
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
                    .unwrap();
            }
            let background = r#"{"ok":true,"ready":false,"background_empty":true}"#;
            let ready = r#"{"ok":true,"ready":true,"background_empty":false}"#;
            let reply = match case {
                "legacy" => r#"{"ok":true,"ready":true}"#,
                "unreadable" => r#"{"ok":true,"ready":false,"background_empty":false}"#,
                _ => background,
            };
            std::fs::write(driver.with_extension("probe"), reply).unwrap();
            std::fs::write(
                driver.with_extension("activate"),
                if case == "still-empty" {
                    background
                } else {
                    ready
                },
            )
            .unwrap();
            match case {
                "paused" => state::set_paused(dir, true).unwrap(),
                "rename" => std::fs::write(dir.join(crate::room_rename::JOURNAL), "{}").unwrap(),
                "pause-on-probe" => {
                    std::fs::write(driver.with_extension("probe.pause"), "").unwrap()
                }
                "rename-on-probe" => {
                    std::fs::write(driver.with_extension("probe.rename"), "").unwrap()
                }
                "pause-on-activation" => {
                    std::fs::write(driver.with_extension("activate.pause"), "").unwrap()
                }
                "rename-on-activation" => {
                    std::fs::write(driver.with_extension("activate.rename"), "").unwrap()
                }
                _ => {}
            }
            let rt = std::sync::RwLock::new(RuntimeInfo {
                driver_block: Some("blocked".into()),
                block_logged: Some("blocked".into()),
                ..Default::default()
            });
            let mut recovery = IdleRecovery::default();
            let now = std::time::Instant::now();
            let probe = || idle_probe(&config, &settings, dir, &driver);
            recovery.check(dir, &rt, now, probe);
            recovery.check(dir, &rt, now + BLOCK_RETRY_MIN, probe);
            recovery.check(dir, &rt, now + BLOCK_RETRY_MIN, || {
                panic!("no duplicate activation")
            });
            let calls = driver_args(&driver);
            match case {
                "off" | "paused" | "rename" => assert!(calls.is_empty(), "{case}"),
                "export-clear" | "export-open" => assert_eq!(
                    calls,
                    ["export-check", "probe", "probe --activate", "export-check"]
                ),
                "export-no-send" => assert_eq!(calls, ["export-check", "probe", "export-check"]),
                "ready" | "still-empty" | "pause-on-activation" | "rename-on-activation" => {
                    assert_eq!(calls, ["probe", "probe --activate"], "{case}")
                }
                _ => assert_eq!(calls, ["probe"], "{case}"),
            }
            assert_eq!(
                rt.read().unwrap().block_logged.is_none(),
                matches!(case, "ready" | "export-clear"),
                "{case}"
            );
            if have_request {
                assert_eq!(std::fs::read_to_string(&pending).unwrap(), request);
            }
        }
    }

    #[test]
    fn idle_queue_rejects_unknown_replies_and_unrelated_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (_, _, driver) = native_rig(dir, &["Fixture"]);
        for raw in [
            "",
            "{}",
            r#"{"ok":false,"ready":true,"background_empty":false}"#,
            r#"{"ok":true,"ready":true,"background_empty":true}"#,
            r#"{"ok":true,"ready":"yes","background_empty":false}"#,
        ] {
            std::fs::write(driver.with_extension("probe"), raw).unwrap();
            assert!(!kakao::idle_ready(&driver, || panic!("invalid reply")));
        }
        let mut rt = RuntimeInfo::default();
        registry_blocked(
            &mut CycleReport::default(),
            &mut rt,
            dir,
            "missing registry".into(),
        );
        let rt = std::sync::RwLock::new(rt);
        let mut recovery = IdleRecovery::default();
        for now in [
            std::time::Instant::now(),
            std::time::Instant::now() + BLOCK_RETRY_MAX,
        ] {
            recovery.check(dir, &rt, now, || panic!("not a driver block"));
        }
        assert_eq!(
            rt.read().unwrap().block_logged.as_deref(),
            Some("missing registry")
        );
    }

    #[test]
    fn scheduler_releases_only_the_reviewed_photo_hold_without_collecting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let settings = dir.join("config.yaml");
        std::fs::write(&settings, "send: {enabled: true}").unwrap();
        let journal = dir.join("photo-pending.json");
        std::fs::write(&journal, b"{").unwrap();
        let mut runtime = RuntimeInfo::default();
        let mut report = CycleReport::default();
        photo_blocked(&mut report, &mut runtime, dir, "photo menu unknown".into());
        assert!(report.collection_blocked);
        let tick = |rt: &mut RuntimeInfo| {
            let config = load_config(&settings, &mut BlockBackoff::default(), dir, rt).unwrap();
            send_queue_due(
                &config,
                rt,
                false,
                crate::send_queue::dispatch_held(dir),
                None,
            )
        };
        assert!(!tick(&mut runtime));
        assert!(runtime.block_logged.is_some());
        assert!(runtime.driver_block.is_none());

        let mut other = runtime.clone();
        driver_blocked(&mut report, &mut other, dir, "unrelated block".into());
        std::fs::rename(&journal, dir.join("reviewed.json")).unwrap();
        assert!(tick(&mut runtime));
        assert!(runtime.block_logged.is_none());
        assert!(!tick(&mut other));
        assert_eq!(other.block_logged.as_deref(), Some("unrelated block"));
        assert_eq!(other.driver_block.as_deref(), Some("unrelated block"));

        state::set_paused(dir, true).unwrap();
        assert!(!tick(&mut runtime));
        state::set_paused(dir, false).unwrap();
        std::fs::write(dir.join(crate::room_rename::JOURNAL), b"{}").unwrap();
        assert!(!tick(&mut runtime));
    }

    /// A driver block keeps requests pending until a cycle ends it.
    #[test]
    fn the_send_queue_waits_while_a_block_is_logged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            send: crate::config::SendConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut runtime = RuntimeInfo::default();
        assert!(send_queue_due(&config, &runtime, false, false, None));
        note_block(dir, &mut runtime, "KakaoTalk is not running after launch");
        assert!(!send_queue_due(&config, &runtime, false, false, None));
        note_unblocked(dir, &mut runtime);
        assert!(send_queue_due(&config, &runtime, false, false, None));
        // The gates it had before stay.
        assert!(!send_queue_due(&config, &runtime, true, false, None));
        assert!(!send_queue_due(&config, &runtime, false, true, None));
        let just_now = Some(std::time::Instant::now());
        assert!(!send_queue_due(&config, &runtime, false, false, just_now));
        let off = Config::default();
        assert!(!send_queue_due(&off, &runtime, false, false, None));
    }

    /// A cycle whose `status` and start guard pass ends the
    /// logged block, so the same block later in that cycle is logged again.
    #[test]
    fn a_clean_cycle_start_ends_the_logged_block() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = native_rig(dir, &[BUDDY]);
        let reason = "missing main KakaoTalk window";
        let mut runtime = RuntimeInfo::default();
        for _ in 0..2 {
            let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| {
                Err(reason.to_string())
            });
            assert!(report.collection_blocked);
        }
        assert_eq!(log_count(dir, &format!("collection blocked: {reason}")), 1);

        let mut calls = 0;
        let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| {
            calls += 1;
            if calls == 1 {
                Ok(false)
            } else {
                Err(reason.to_string())
            }
        });
        assert!(report.collection_blocked);
        assert_eq!(log_count(dir, "collection unblocked"), 1);
        assert_eq!(log_count(dir, &format!("collection blocked: {reason}")), 2);
    }

    /// A migrated `kmsg:` block is noted once, not per pass or per
    /// start.
    #[test]
    fn a_migrated_kmsg_block_is_noted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "kmsg:\n  self_chat: My Self Chat\n").unwrap();
        let config = load_config(
            &path,
            &mut BlockBackoff::default(),
            dir,
            &mut RuntimeInfo::default(),
        )
        .unwrap();
        assert_eq!(config.kakao.self_chat.as_deref(), Some("My Self Chat"));
        // A directory in the log's place fails the append: the note is not
        // marked as logged, and the next start writes it.
        std::fs::create_dir(dir.join("relay.log")).unwrap();
        log_kmsg_note_once(&config, &mut false, dir);
        assert!(!dir.join(KMSG_NOTE_MARKER).exists());
        std::fs::remove_dir(dir.join("relay.log")).unwrap();
        let mut logged = false;
        for _ in 0..3 {
            log_kmsg_note_once(&config, &mut logged, dir);
        }
        assert_eq!(log_count(dir, "kmsg: section was removed"), 1);
        // After a restart the note is not repeated, and the block stays.
        log_kmsg_note_once(&config, &mut false, dir);
        assert_eq!(log_count(dir, "kmsg: section was removed"), 1);
        assert!(config.extra.contains_key("kmsg"));
        // A config without the block stays quiet.
        let mut logged = false;
        log_kmsg_note_once(&Config::default(), &mut logged, dir);
        assert!(!logged);
        assert_eq!(log_count(dir, "kmsg: section was removed"), 1);
    }

    /// A config that does not load follows the block
    /// backoff and is logged once per state; a load that succeeds resets the
    /// backoff.
    #[test]
    fn a_config_that_does_not_load_backs_off_and_logs_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "chats:\n  - {name: Garden Club, kind: committee}\n").unwrap();
        let mut backoff = BlockBackoff::default();
        let mut runtime = RuntimeInfo::default();
        for expected in [60, 120, 240] {
            let delay = load_config(&path, &mut backoff, dir, &mut runtime).unwrap_err();
            assert_eq!(delay, Duration::from_secs(expected));
        }
        assert_eq!(log_count(dir, "collection blocked: cannot load config"), 1);
        assert_eq!(runtime.errors.len(), 1);

        let sending = Config {
            send: crate::config::SendConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!send_queue_due(&sending, &runtime, false, false, None));

        // Fixed: the block ends at the load, once, and sending resumes.
        std::fs::write(&path, "chats:\n  - {name: Garden Club, kind: group}\n").unwrap();
        for _ in 0..2 {
            assert!(load_config(&path, &mut backoff, dir, &mut runtime).is_ok());
        }
        assert!(runtime.block_logged.is_none());
        assert_eq!(log_count(dir, "collection unblocked"), 1);
        assert!(send_queue_due(&sending, &runtime, false, false, None));
        std::fs::write(&path, "chats: [").unwrap();
        let delay = load_config(&path, &mut backoff, dir, &mut runtime).unwrap_err();
        assert_eq!(delay, BLOCK_RETRY_MIN);

        // A cycle block is not the config's to end.
        let mut blocked = RuntimeInfo::default();
        note_block(dir, &mut blocked, "missing main KakaoTalk window");
        std::fs::write(&path, "chats: []\n").unwrap();
        assert!(load_config(&path, &mut BlockBackoff::default(), dir, &mut blocked).is_ok());
        assert!(blocked.block_logged.is_some());
    }

    /// A config block that replaced a
    /// KakaoTalk block hands it back when the config loads again, so the
    /// send queue keeps waiting until a cycle runs unblocked.
    #[test]
    fn a_config_recovery_keeps_the_kakaotalk_block_it_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("config.yaml");
        let sending = Config {
            send: crate::config::SendConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let kakao = "KakaoTalk blocked: login form";
        let mut runtime = RuntimeInfo::default();
        note_block(dir, &mut runtime, kakao);

        std::fs::write(&path, "chats: [").unwrap();
        for _ in 0..2 {
            load_config(&path, &mut BlockBackoff::default(), dir, &mut runtime).unwrap_err();
        }
        assert!(runtime
            .block_logged
            .as_deref()
            .is_some_and(|reason| reason.starts_with(CONFIG_BLOCK)));

        std::fs::write(&path, "chats: []\n").unwrap();
        for _ in 0..2 {
            assert!(load_config(&path, &mut BlockBackoff::default(), dir, &mut runtime).is_ok());
        }
        assert_eq!(runtime.block_logged.as_deref(), Some(kakao));
        assert!(!send_queue_due(&sending, &runtime, false, false, None));
        assert_eq!(log_count(dir, "collection unblocked"), 0);
        assert_eq!(log_count(dir, &format!("collection blocked: {kakao}")), 2);

        // A cycle that runs unblocked ends it, and the queue runs again.
        note_unblocked(dir, &mut runtime);
        assert!(send_queue_due(&sending, &runtime, false, false, None));
        // The next config failure starts from no block: its recovery ends it.
        std::fs::write(&path, "chats: [").unwrap();
        load_config(&path, &mut BlockBackoff::default(), dir, &mut runtime).unwrap_err();
        std::fs::write(&path, "chats: []\n").unwrap();
        assert!(load_config(&path, &mut BlockBackoff::default(), dir, &mut runtime).is_ok());
        assert!(runtime.block_logged.is_none());
    }

    /// Pruning a room that is no longer managed is saved at
    /// once, even when the cycle then blocks before any room records.
    #[test]
    fn pruned_rooms_failing_is_saved_before_any_room_records() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = native_rig(dir, &[BUDDY]);
        let mut seeded = RoomsFailing::default();
        let refused = Err((kakao::BlockerCause::RefusedOther, String::new()));
        seeded.record("no-longer-managed", refused, "earlier", &state::now_local());
        seeded.save(dir).unwrap();

        let mut calls = 0;
        let report = guarded_cycle(
            dir,
            &config,
            &client,
            &mut RuntimeInfo::default(),
            &mut |_| {
                calls += 1;
                if calls == 1 {
                    Ok(false)
                } else {
                    Err("main window disappeared".to_string())
                }
            },
        );

        assert!(report.collection_blocked);
        assert!(report.rooms.is_empty());
        let pruned = RoomsFailing::load(dir);
        assert!(pruned.rooms.is_empty());
        assert!(pruned.resolved.is_empty());
    }

    /// A file UI with no file rows that records the windows it closes.
    struct ClosingUi {
        closed: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl RoomFileUi for ClosingUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            Ok(())
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<files::RowSnapshot>, String> {
            Ok(Vec::new())
        }

        fn press_save(
            &self,
            _room: &str,
            _file: &files::FileRow,
        ) -> Result<files::PressReply, String> {
            Ok(files::PressReply::default())
        }

        fn close_window(&self, room: &str) -> Result<(), String> {
            self.closed.borrow_mut().push(room.to_string());
            Ok(())
        }
    }

    /// After a refusal over a title another row shares, the
    /// files cleanup closes no window by that title (it may be the other
    /// room's); any other refusal still closes the room's window.
    #[test]
    fn a_refusal_over_a_shared_title_closes_no_window_by_that_title() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
        for chat in &mut config.chats {
            chat.files_allowed = true;
        }
        config.files = crate::config::FilesConfig {
            enabled: true,
            download_dir: Some(dir.display().to_string()),
            ..Default::default()
        };
        let cases = [
            (
                r#"{"error":"[REFUSED] a window titled 'Sample Buddy' is open and another row shares the title"}"#,
                Vec::new(),
            ),
            (
                r#"{"error":"[AMBIGUOUS] a window titled 'Sample Buddy' (direct) is open and another chat-list row shares the title (0 rows unreadable on the first pass)"}"#,
                Vec::new(),
            ),
            (
                r#"{"error":"[AMBIGUOUS] 2 chat-list rows are titled 'Sample Buddy' (0 rows unreadable on the first pass)"}"#,
                Vec::new(),
            ),
            (REFUSED, vec![BUDDY.to_string()]),
        ];
        for (reply, expected) in cases {
            set_open_reply(&driver, BUDDY, Some(reply));
            let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut RuntimeInfo::default(),
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                false,
                &mut |_| {},
                Some(Box::new(ClosingUi {
                    closed: closed.clone(),
                })),
            );
            assert!(report.rooms[0].error.is_some(), "{reply}");
            assert_eq!(*closed.borrow(), expected, "{reply}");
        }
    }

    /// A shared-title refusal (a direct room's window open while a
    /// group row shares its title) blocks the room as
    /// `open_window_shared_title`, and nothing after the refused `open`
    /// reaches the driver (no close, reopen or retry); the next read without
    /// error records the resolution.
    #[test]
    fn a_shared_title_window_refusal_blocks_the_room_until_a_clean_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[BUDDY]);
        config.chats[0].kind = Some(crate::config::RoomKind::Direct);
        set_open_reply(
            &driver,
            BUDDY,
            Some(
                r#"{"error":"[AMBIGUOUS] a window titled 'Sample Buddy' (direct) is open and another chat-list row shares the title (0 rows unreadable on the first pass; 2 rows titled; direct 1, group 1)"}"#,
            ),
        );
        let report = native_cycle(dir, &config, &client, &[]);
        let slug = report.rooms[0].slug.clone();
        let args = driver_args(&driver);
        assert_eq!(
            args.last().map(String::as_str),
            Some("open Sample Buddy --kind direct"),
            "{args:?}"
        );
        assert_eq!(
            args.iter().filter(|line| line.starts_with("open")).count(),
            1
        );
        let blocker = RoomsFailing::load(dir).rooms[&slug]
            .blocker
            .clone()
            .unwrap();
        assert_eq!(blocker.cause, kakao::BlockerCause::OpenWindowSharedTitle);
        assert!(
            blocker.detail.contains("2 rows titled; direct 1, group 1"),
            "{}",
            blocker.detail
        );

        set_open_reply(&driver, BUDDY, None);
        let report = native_cycle(dir, &config, &client, &[]);
        let read = report.rooms[0].read;
        assert!(read > 0, "{:?}", report.rooms[0]);
        let failing = RoomsFailing::load(dir);
        assert!(failing.rooms.is_empty());
        let resolved = &failing.resolved[&slug];
        assert_eq!(resolved.cause, kakao::BlockerCause::OpenWindowSharedTitle);
        assert_eq!(resolved.blocked_since, blocker.first_seen);
        assert_eq!(resolved.read, read);
    }

    /// One file row (`agenda.pdf`, 1 KB) whose press shows a confirmation
    /// dialog that is its own window, unless `scroll_error` stops the
    /// pass first; records every call. `reply`, when set, is the press's
    /// reply instead.
    struct DialogUi {
        scroll_error: Option<String>,
        press_error: Option<String>,
        reply: Option<files::PressReply>,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl RoomFileUi for DialogUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            self.calls.borrow_mut().push("scroll".to_string());
            self.scroll_error.clone().map_or(Ok(()), Err)
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<files::RowSnapshot>, String> {
            self.calls.borrow_mut().push("list".to_string());
            Ok(vec![files::RowSnapshot {
                index: 0,
                native_sender: None,
                save_error: None,
                texts: ["Hana Seo", "agenda.pdf", "Size: 1.0KB"]
                    .map(String::from)
                    .to_vec(),
                has_save: true,
            }])
        }

        fn press_save(
            &self,
            _room: &str,
            _file: &files::FileRow,
        ) -> Result<files::PressReply, String> {
            self.calls.borrow_mut().push("save".to_string());
            if let Some(err) = &self.press_error {
                return Err(err.clone());
            }
            Ok(self.reply.clone().unwrap_or_else(|| files::PressReply {
                dialog: Some(files::SaveDialog {
                    owner: "window".to_string(),
                    buttons: vec!["Download".to_string(), "Cancel".to_string()],
                    ..Default::default()
                }),
                ..Default::default()
            }))
        }

        fn close_window(&self, _room: &str) -> Result<(), String> {
            self.calls.borrow_mut().push("close".to_string());
            Ok(())
        }
    }

    /// One cycle over `BUDDY` with a `DialogUi`: its calls, the room's counts
    /// and the runtime.
    pub(crate) fn dialog_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        scroll_error: Option<String>,
        press_error: Option<String>,
    ) -> (Vec<String>, RoomCycleCount, RuntimeInfo) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut runtime = RuntimeInfo::default();
        let mut report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(DialogUi {
                scroll_error,
                press_error,
                reply: None,
                calls: calls.clone(),
            })),
        );
        let room = report.rooms.remove(0);
        assert!(room.error.is_none(), "{:?}", room.error);
        let calls = calls.take();
        (calls, room, runtime)
    }

    /// `native_rig` over `rooms` with files on, saving into `dir/downloads`.
    pub(crate) fn dialog_rig(
        dir: &Path,
        rooms: &[&str],
    ) -> (Config, KakaoClient, std::path::PathBuf) {
        let (mut config, client, _) = native_rig(dir, rooms);
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        for chat in &mut config.chats {
            chat.files_allowed = true;
        }
        config.files = crate::config::FilesConfig {
            enabled: true,
            download_dir: Some(downloads.display().to_string()),
            ..Default::default()
        };
        (config, client, downloads)
    }

    #[test]
    fn files_need_consent_for_the_specific_room_even_with_the_master_switch_on() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, _) = dialog_rig(dir, &[BUDDY, "Quiet"]);
        config.chats[0].files_allowed = false;
        let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, None);
        assert!(room.read > 0);
        assert_eq!(room.files, 0);
        // The second room still gets its file pass.
        assert_eq!(calls.iter().filter(|s| s.as_str() == "save").count(), 1);
        assert_eq!(runtime.files_awaiting_confirmation[0].room, "Quiet");
    }

    #[test]
    fn file_preflight_precedes_even_a_blocking_driver_status() {
        for cause in ["download folder", "files.json", "file-receipts.json"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, downloads) = dialog_rig(dir, &[BUDDY]);
            if cause == "download folder" {
                std::fs::remove_dir(downloads).unwrap();
            } else {
                std::fs::create_dir(dir.join(cause)).unwrap();
            }
            set_status_reply(client.driver(), r#"{"error":"unavailable"}"#);
            let mut runtime = RuntimeInfo::default();
            let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| {
                panic!("guard reached after failed status")
            });
            assert!(report.collection_blocked);
            assert!(report
                .files_deferred
                .as_deref()
                .is_some_and(|e| e.contains(cause)));
        }
    }

    #[test]
    fn blocked_retries_report_file_preflight_once_until_it_changes_or_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &[BUDDY]);
        set_status_reply(client.driver(), r#"{"error":"unavailable"}"#);
        let mut runtime = RuntimeInfo::default();
        let mut cycle = |reason: Option<&str>, logged: usize| {
            let report = guarded_cycle(dir, &config, &client, &mut runtime, &mut |_| {
                panic!("guard reached after failed status")
            });
            assert!(report.collection_blocked);
            match reason {
                Some(cause) => assert!(report
                    .files_deferred
                    .as_deref()
                    .is_some_and(|s| s.contains(cause))),
                None => assert!(report.files_deferred.is_none()),
            }
            let prefix = "files: no file saved:";
            assert_eq!(log_count(dir, prefix), logged);
            assert_eq!(
                runtime.errors.iter().filter(|e| e.contains(prefix)).count(),
                logged
            );
        };

        std::fs::remove_dir(&downloads).unwrap();
        cycle(Some("download folder"), 1);
        cycle(Some("download folder"), 1);
        let ring = dir.join("files.json");
        std::fs::create_dir(&ring).unwrap();
        cycle(Some("files.json"), 2);
        cycle(Some("files.json"), 2);
        std::fs::remove_dir(&ring).unwrap();
        cycle(Some("download folder"), 3);
        std::fs::create_dir(&downloads).unwrap();
        cycle(None, 3);
        std::fs::remove_dir(&downloads).unwrap();
        cycle(Some("download folder"), 4);
        assert_eq!(log_count(dir, "collection blocked:"), 1);
    }

    #[test]
    fn unavailable_download_folder_defers_once_without_losing_messages() {
        use std::os::unix::fs::PermissionsExt;
        for missing in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, downloads) = dialog_rig(dir, &[BUDDY, PAL]);
            if missing {
                std::fs::remove_dir(&downloads).unwrap();
            } else {
                std::fs::set_permissions(&downloads, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, None);
            if !missing {
                std::fs::set_permissions(&downloads, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
            assert!(room.read > 0 && runtime.room_counts.len() == 2);
            assert!(calls.iter().all(|call| call == "close"), "{calls:?}");
            let needle = format!("cannot read download folder {}", downloads.display());
            assert_eq!(
                runtime
                    .errors
                    .iter()
                    .filter(|e| e.contains(&needle))
                    .count(),
                1
            );
            assert_eq!(log_count(dir, &needle), 1);
        }
    }

    #[test]
    fn unreadable_file_ring_blocks_every_press_and_preserves_the_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY, PAL]);
        let path = dir.join("files.json");
        let original = br#"{"rings":{"Room":["original"]}}"#;
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, None);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(room.read > 0);
        assert!(calls.iter().all(|call| call == "close"), "{calls:?}");
        assert_eq!(
            runtime
                .errors
                .iter()
                .filter(|e| e.contains("files.json"))
                .count(),
            1
        );
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    /// A press whose dialog is its own window marks the file awaiting
    /// and leaves the room's window open; later cycles make no file input in
    /// that room (no scroll, listing, Save or close) until the file lands and
    /// reconcile promotes it, and then the pass runs again.
    #[test]
    fn a_room_awaiting_a_confirmation_gets_no_file_input_until_the_file_lands() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &[BUDDY]);

        let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, None);
        assert_eq!(calls, ["scroll", "list", "save"]);
        assert_eq!((room.files_awaiting, room.files_failed), (1, 0));
        let awaiting = &runtime.files_awaiting_confirmation;
        assert_eq!(awaiting.len(), 1);
        assert_eq!(
            (awaiting[0].room.as_str(), awaiting[0].name.as_str()),
            (BUDDY, "agenda.pdf")
        );

        let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, None);
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(room.files_awaiting, 0);
        assert_eq!(runtime.files_awaiting_confirmation.len(), 1);

        // The operator answered and the file landed: promoted at cycle start,
        // so the row is captured, nothing is pressed, and the window closes.
        std::fs::write(downloads.join("agenda.pdf"), [b'x'; 1024]).unwrap();
        let (calls, _, runtime) = dialog_cycle(dir, &config, &client, None, None);
        assert_eq!(calls, ["scroll", "list", "close"]);
        assert!(runtime.files_awaiting_confirmation.is_empty());
    }

    /// A press whose observed warning the driver accepted is counted in
    /// the room's `files_confirmed` and the cycle's total, awaits nothing,
    /// and the room's window closes as usual.
    #[test]
    fn an_accepted_warning_is_counted_and_the_room_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY]);
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut runtime = RuntimeInfo::default();

        let mut report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(DialogUi {
                scroll_error: None,
                press_error: None,
                reply: Some(files::tests::warning_reply(Some(true))),
                calls: calls.clone(),
            })),
        );

        let room = report.rooms.remove(0);
        assert_eq!(calls.take(), ["scroll", "list", "save", "close"]);
        assert_eq!((room.files_confirmed, room.files_awaiting), (1, 0));
        assert_eq!(runtime.files_confirmed_last_cycle, 1);
        assert!(runtime.files_awaiting_confirmation.is_empty());
    }

    /// No file rows; every close is refused because a dialog is up.
    struct RefusedCloseUi;

    impl RoomFileUi for RefusedCloseUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            Ok(())
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<files::RowSnapshot>, String> {
            Ok(Vec::new())
        }

        fn press_save(
            &self,
            _room: &str,
            _file: &files::FileRow,
        ) -> Result<files::PressReply, String> {
            Ok(files::PressReply::default())
        }

        fn close_window(&self, room: &str) -> Result<(), String> {
            Err(format!(
                "agent-kakao-driver close: [REFUSED] a dialog is open on the room's window \
                 ('{room}')"
            ))
        }
    }

    /// A close the driver refuses (a dialog may be up) leaves the window
    /// open with a log line and counts nothing: no error, no failure.
    #[test]
    fn a_refused_close_leaves_the_window_open_and_counts_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY]);
        let mut runtime = RuntimeInfo::default();

        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(RefusedCloseUi)),
        );

        let room = &report.rooms[0];
        assert!(room.error.is_none(), "{:?}", room.error);
        assert_eq!((room.files_failed, room.native_failures), (0, 0));
        assert!(runtime.errors.is_empty(), "{:?}", runtime.errors);
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
        assert!(
            log.contains(&format!("files {BUDDY}: window left open: ")),
            "{log}"
        );
    }

    /// Puts an entry for `room` in the ring that awaits a Save confirmation.
    fn await_confirmation(dir: &Path, room: &str) {
        let mut ring = files::FileRing::load(dir);
        ring.add_pending(
            room,
            files::PendingFile {
                key: "k1".to_string(),
                slug: "sample-buddy".to_string(),
                sender: None,
                time_raw: None,
                name: "agenda.pdf".to_string(),
                size_bytes: Some(1024),
                size_label: "1.0KB".to_string(),
                expiry: None,
                pressed_at: state::now_local_string(),
                pressed_at_is_start: true,
                message_id: None,
                awaiting: Some(files::AWAITING_CONFIRMATION.to_string()),
                dialog: None,
            },
        );
        ring.save(dir).unwrap();
    }

    /// The chats-tab guard is told to close no stray window while any
    /// Save confirmation awaits, at cycle start and before each room.
    #[test]
    fn the_guard_closes_no_stray_window_while_a_confirmation_awaits() {
        for awaiting in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, _) = dialog_rig(dir, &[BUDDY]);
            if awaiting {
                await_confirmation(dir, BUDDY);
            }
            let mut close_strays = Vec::new();

            poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut RuntimeInfo::default(),
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |close| {
                    close_strays.push(close);
                    Ok(false)
                },
                false,
                &mut |_| {},
                Some(Box::new(DialogUi {
                    scroll_error: None,
                    press_error: None,
                    reply: None,
                    calls: Default::default(),
                })),
            );

            assert_eq!(close_strays, [!awaiting, !awaiting], "awaiting {awaiting}");
        }
    }

    /// A press refused because a dialog is open elsewhere (this room
    /// awaits nothing) stops the pass, is counted, and the room's window is
    /// still closed: closing it cannot reach another room's dialog.
    #[test]
    fn a_dialog_refusal_elsewhere_still_closes_the_room() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY]);
        let refusal = format!(
            "agent-kakao-driver press-save: [REFUSED] a dialog is open on the room's window \
             ('{BUDDY}')"
        );

        let (calls, room, runtime) = dialog_cycle(dir, &config, &client, None, Some(refusal));

        assert_eq!(calls, ["scroll", "list", "save", "close"]);
        assert_eq!((room.files_failed, room.files_awaiting), (0, 0));
        assert_eq!(runtime.files_dialog_refusals_last_cycle, 1);
    }

    /// The single close path skips a room awaiting a Save confirmation
    /// on every outcome, a failed read included, while another room in the
    /// same cycle is still closed (the driver's close only looks for a sheet
    /// on the window it closes).
    #[test]
    fn an_awaiting_room_is_never_closed_while_other_rooms_are() {
        const PAL: &str = "Sample Pal";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY, PAL]);
        let driver = dir.join("agent-kakao-driver");
        set_open_reply(
            &driver,
            BUDDY,
            Some(r#"{"error":"[WINDOW_NOT_READY] chat window for 'Sample Buddy' did not open"}"#),
        );
        await_confirmation(dir, BUDDY);
        let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(ClosingUi {
                closed: closed.clone(),
            })),
        );

        assert!(report.rooms[0].error.is_some(), "{:?}", report.rooms[0]);
        assert!(report.rooms[1].error.is_none(), "{:?}", report.rooms[1]);
        assert_eq!(*closed.borrow(), [PAL]);
        let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
        assert!(
            log.contains(&format!(
                "files {BUDDY}: window left open: a Save confirmation is awaiting"
            )),
            "{log}"
        );
    }

    /// After a plain `scroll-bottom` refusal the room's windows are not
    /// closed either: closing by title could press the other window.
    #[test]
    fn a_scroll_refusal_closes_no_window() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &[BUDDY]);

        let refusal = format!(
            "agent-kakao-driver scroll-bottom: [REFUSED] 2 windows have the room's title ('{BUDDY}')"
        );
        let (calls, room, _) = dialog_cycle(dir, &config, &client, Some(refusal), None);

        assert_eq!(calls, ["scroll"]);
        assert_eq!(room.files_scroll_failed, 1);
    }

    const RETRY_ROOM: &str = "Retry Room";

    /// A native-read dump of left-side messages, each `(author, body,
    /// time_raw, date?)`; a dated message gets its own date separator row.
    /// A trailing separator keeps even a one-message dump above the
    /// stale-dump guard's one-row floor.
    fn read_dump(chat: &str, messages: &[(&str, &str, &str, Option<&str>)]) -> String {
        let mut rows: Vec<String> = Vec::new();
        let separator = |index: usize, y: usize, date: &str| {
            format!(
                r#"{{"index":{index},"frame":{{"x":24,"y":{y},"w":760,"h":28}},"items":[{{"role":"AXTextArea","value":"{date}"}}]}}"#
            )
        };
        for (author, body, time, date) in messages {
            let y = 400 + 70 * rows.len();
            if let Some(date) = date {
                rows.push(separator(rows.len(), y, date));
            }
            let y = 400 + 70 * rows.len();
            let body = serde_json::to_string(body).unwrap();
            rows.push(format!(
                r#"{{"index":{index},"frame":{{"x":24,"y":{y},"w":760,"h":64}},"items":[{{"role":"AXStaticText","value":"{author}","frame":{{"x":80,"y":{y},"w":100,"h":16}}}},{{"role":"AXTextArea","value":{body},"frame":{{"x":80,"y":{body_y},"w":240,"h":40}}}},{{"role":"AXStaticText","value":"{time}","frame":{{"x":330,"y":{time_y},"w":60,"h":14}}}}]}}"#,
                index = rows.len(),
                y = y,
                body_y = y + 20,
                time_y = y + 50,
            ));
        }
        rows.push(separator(rows.len(), 400 + 70 * rows.len(), "2026-12-31"));
        format!(
            r#"{{"chat":"{chat}","transcript":{{"x":24,"y":391,"w":760,"h":692}},"rows":[{}]}}"#,
            rows.join(",")
        )
    }

    /// A driver-backed room, files off, whose `read` serves
    /// `dir/read-dump.json` (the `read_dump` above, rewritable per cycle).
    /// Returns the config and the client; every `retry_cycle` on them shares
    /// one bus and state dir under `dir`.
    fn retry_rig(dir: &Path) -> (Config, KakaoClient) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            dir.join("read-dump.json"),
            read_dump(
                RETRY_ROOM,
                &[
                    ("Hana Seo", "older", "09:00", Some("2026-09-01")),
                    ("Hana Seo", "newer", "09:00", Some("2026-09-02")),
                ],
            ),
        )
        .unwrap();
        set_chats_reply_at(dir, &[(RETRY_ROOM, "Sep 15")]);
        let driver = dir.join("agent-kakao-driver");
        std::fs::write(
            &driver,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  status) printf '%s\n' '{READY_STATUS}' ;;
  open) printf '{{"ok":true,"title":"%s","opened":true}}\n' "$2" ;;
  chats) cat '{}' ;;
  read) cat '{}' ;;
esac
"#,
                dir.join("chats.json").display(),
                dir.join("read-dump.json").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bus = dir.join("bus");
        std::fs::create_dir_all(&bus).unwrap();
        let config = Config {
            sync_root: bus.display().to_string(),
            timezone: Some(jiff::tz::TimeZone::get("Asia/Seoul").unwrap()),
            // The window tests read at the largest allowed window.
            read_limit: crate::config::MAX_READ_LIMIT,
            chats: vec![crate::config::ChatConfig {
                name: RETRY_ROOM.to_string(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        (config, KakaoClient::new(driver))
    }

    /// `set_chats_reply` for a rig without the native_rig driver naming.
    fn set_chats_reply_at(dir: &Path, rows: &[(&str, &str)]) {
        let rows: Vec<serde_json::Value> = rows
            .iter()
            .enumerate()
            .map(|(index, (title, label))| {
                serde_json::json!({"index": index, "items": [
                    {"role": "AXStaticText", "value": title},
                    {"role": "AXStaticText", "value": label},
                ]})
            })
            .collect();
        let dump = serde_json::json!({ "rows": rows }).to_string();
        std::fs::write(dir.join("chats.json"), dump).unwrap();
    }

    /// Puts a file where the room's `day` directory should be, so every
    /// envelope write for that day fails until the returned path is removed.
    fn block_day(config: &Config, day: &str) -> std::path::PathBuf {
        let room_dir = config
            .sync_root()
            .join("messages")
            .join(&build_slug_map(config, &config.sync_root()).unwrap()[RETRY_ROOM]);
        std::fs::create_dir_all(&room_dir).unwrap();
        let blocked = room_dir.join(day);
        std::fs::write(&blocked, b"").unwrap();
        blocked
    }

    fn retry_cycle(dir: &Path, config: &Config, client: &KakaoClient) -> RoomCycleCount {
        let mut report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            None,
        );
        report.rooms.remove(0)
    }

    fn write_photo_dump(dir: &Path, dump: &str) {
        std::fs::write(dir.join("read-dump.json"), photo_dump(dump)).unwrap();
    }

    fn photo_dump(dump: &str) -> String {
        let mut dump: serde_json::Value = serde_json::from_str(dump).unwrap();
        for row in dump["rows"].as_array_mut().unwrap() {
            for item in row["items"].as_array_mut().unwrap() {
                if item["value"] == "photo" {
                    *item = serde_json::json!({"role":"AXImage","frame":{"x":80,"y":400,"w":212,"h":150}});
                }
            }
        }
        dump.to_string()
    }

    fn night_photo_rig(dir: &Path, marked: bool, ready: bool) -> (Config, KakaoClient) {
        night_photo_pair(dir, marked, ready, "after")
    }

    fn night_photo_pair(
        dir: &Path,
        marked: bool,
        ready: bool,
        second: &str,
    ) -> (Config, KakaoClient) {
        let (mut config, client, _) = dialog_rig(dir, &[BUDDY]);
        config.timezone = Some(state::kst());
        config.files.photos_enabled = true;
        config.chats[0].photos_allowed = true;
        if marked {
            let mut store = DedupeStore::default();
            store.observe_high_water(BUDDY, "2026-10-08T03:00:00+09:00");
            store.save(dir).unwrap();
        }
        let mut dump: serde_json::Value = serde_json::from_str(&photo_dump(&read_dump(
            BUDDY,
            &[
                ("Ari", "photo", "21:00", Some("2026-10-08")),
                ("Ari", second, "21:01", None),
            ],
        )))
        .unwrap();
        dump["ready"] = ready.into();
        dump["photo_sha256"] = "a".repeat(64).into();
        let driver = client.driver();
        std::fs::write(
            format!("{}.read.{BUDDY}", driver.display()),
            dump.to_string(),
        )
        .unwrap();
        std::fs::write(
            driver.with_extension("png"),
            [137, 80, 78, 71, 13, 10, 26, 10, 1],
        )
        .unwrap();
        (config, client)
    }

    fn night_photo_cycle(dir: &Path, config: &Config, client: &KakaoClient) -> CycleReport {
        let clock = state::parse_rfc3339("2026-10-09T03:00:00+09:00")
            .unwrap()
            .to_zoned_datetime(config.time_zone());
        let prior = TEST_TODAY.with(|day| day.replace(Some(clock.date())));
        TEST_READ_CLOCK.set(Some(Box::new(move || clock.clone())));
        let report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(ClosingUi {
                closed: Default::default(),
            })),
        );
        TEST_READ_CLOCK.set(None);
        TEST_TODAY.with(|day| day.set(prior));
        report
    }

    #[test]
    fn partial_first_collection_keeps_the_photo_cutoff_through_a_write_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = night_photo_rig(dir, false, true);
        let driver = client.driver();
        let mut dump: serde_json::Value = serde_json::from_str(&photo_dump(&read_dump(
            BUDDY,
            &[
                ("Ari", "photo", "20:00", Some("2026-10-07")),
                ("Ari", "middle", "07:30", Some("2026-10-08")),
                ("Ari", "photo", "21:00", None),
            ],
        )))
        .unwrap();
        dump["photo_sha256"] = "a".repeat(64).into();
        std::fs::write(
            format!("{}.read.{BUDDY}", driver.display()),
            dump.to_string(),
        )
        .unwrap();
        let room = config.sync_root().join("messages").join("sample-buddy");
        std::fs::create_dir_all(&room).unwrap();
        let blocked = room.join("2026-10-08");
        std::fs::write(&blocked, "fixture").unwrap();

        let first = night_photo_cycle(dir, &config, &client);
        assert_eq!(first.new_messages, 1);
        assert!(first.rooms[0].error.is_some());
        let marks = DedupeStore::load(dir).unwrap();
        assert!(marks.high_water.contains_key(BUDDY));
        assert!(marks.resume[BUDDY].mark.is_empty());

        std::fs::remove_file(blocked).unwrap();
        let retry = night_photo_cycle(dir, &config, &client);
        assert_eq!(
            (retry.new_messages, retry.files_captured, retry.files_failed),
            (2, 0, 0)
        );
        assert!(retry.rooms[0].error.is_none());
        assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
        assert_eq!(
            log_count(dir, "1 photo skipped (outside first collection day)"),
            2
        );
        assert_eq!(night_photo_cycle(dir, &config, &client).new_messages, 0);
        assert_eq!(filed(&config, "id").len(), 3);
        assert!(!driver_args(driver)
            .iter()
            .any(|call| call.starts_with("download-photo ")));
        assert!(!config.sync_root().join("media/captured.jsonl").exists());
    }

    #[test]
    fn two_photos_in_one_read_link_to_their_own_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = night_photo_pair(dir, true, true, "photo");
        let report = night_photo_cycle(dir, &config, &client);
        assert!(!report.collection_blocked);
        assert_eq!(report.new_messages, 2);
        assert_eq!((report.files_captured, report.files_failed), (2, 0));

        let calls = driver_args(client.driver());
        assert_eq!(calls.iter().filter(|a| a.starts_with("read ")).count(), 1);
        let downloads: Vec<_> = calls
            .iter()
            .filter(|a| a.starts_with("download-photo "))
            .collect();
        assert_eq!(downloads.len(), 2);
        let root = config.sync_root();
        let manifest = std::fs::read(root.join("media/captured.jsonl")).unwrap();
        let captures = files::current_captures(manifest.as_slice()).unwrap();
        assert_eq!(captures.len(), 2);
        assert_ne!(captures[0].message_id, captures[1].message_id);
        let day = root
            .join("messages")
            .join(&report.rooms[0].slug)
            .join("2026-10-08");
        // Row zero is the date separator. Each file name records the requested row.
        let pin = "a".repeat(64);
        for (row, time) in [(1usize, "210000"), (2, "210100")] {
            assert!(downloads[row - 1].starts_with(&format!("download-photo {BUDDY} {row} {pin} ")));
            let capture = &captures[row - 1];
            assert_eq!(capture.name, format!("fixture-{row}.png"));
            assert!(Path::new(&capture.saved_path).is_file());
            let id = capture.message_id.as_deref().unwrap();
            let envelope = day.join(format!("{time}-{}.json", kakao::id_prefix(id)));
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(envelope).unwrap()).unwrap();
            assert_eq!(saved["message"]["id"], id);
            assert_eq!(saved["message"]["attachments"][0]["type"], "photo");
        }
    }

    #[test]
    fn previous_evening_photo_is_linked_once_or_logged_as_first_collection_history() {
        for marked in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = night_photo_rig(dir, marked, true);
            let first = night_photo_cycle(dir, &config, &client);
            assert_eq!(first.new_messages, 2);
            assert_eq!(first.files_captured, u32::from(marked));
            assert_eq!(first.files_failed, 0);
            assert_eq!(first.rooms[0].files_failed, 0);
            assert!(first.rooms[0].error.is_none());
            assert!(!first.collection_blocked);
            let second = night_photo_cycle(dir, &config, &client);
            assert_eq!((second.new_messages, second.files_captured), (0, 0));
            assert_eq!(
                driver_args(client.driver())
                    .iter()
                    .filter(|a| a.starts_with("download-photo "))
                    .count(),
                usize::from(marked)
            );
            let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
            assert_eq!(
                log.matches("1 photo skipped (outside first collection day)")
                    .count(),
                usize::from(!marked)
            );
            let manifest = config.sync_root().join("media/captured.jsonl");
            if marked {
                let entry: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
                let slug = &first.rooms[0].slug;
                let envelope = config
                    .sync_root()
                    .join("messages")
                    .join(slug)
                    .join("2026-10-08")
                    .join(format!(
                        "210000-{}.json",
                        kakao::id_prefix(entry["message_id"].as_str().unwrap())
                    ));
                let saved: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(envelope).unwrap()).unwrap();
                assert_eq!(saved["message"]["id"], entry["message_id"]);
                assert_eq!(saved["message"]["attachments"][0]["type"], "photo");
            } else {
                assert!(!manifest.exists());
            }
        }
    }

    #[test]
    fn photo_skips_explain_unavailable_capture_only_for_consented_rooms() {
        for (case, reason) in [
            ("storage", Some("file capture deferred")),
            ("unconfigured", Some("file capture unavailable")),
            ("rendering", Some("transcript not ready")),
            ("window", Some("outside read_limit window")),
            ("global off", None),
            ("room off", None),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client) = night_photo_rig(dir, true, case != "rendering");
            match case {
                "window" => config.read_limit = 1,
                "unconfigured" => config.files.download_dir = None,
                "rendering" => (),
                _ => {
                    config.files.photos_enabled = case != "global off";
                    config.chats[0].photos_allowed = case != "room off";
                    std::fs::remove_dir(dir.join("downloads")).unwrap();
                }
            }
            let report = night_photo_cycle(dir, &config, &client);
            assert_eq!(report.new_messages, 2, "{case}");
            assert_eq!(report.files_failed, u32::from(reason.is_some()), "{case}");
            assert!(
                !driver_args(client.driver())
                    .iter()
                    .any(|a| a.starts_with("download-photo ")),
                "{case}"
            );
            let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
            assert_eq!(
                log.matches("photo skipped").count(),
                usize::from(reason.is_some()),
                "{case}"
            );
            if let Some(reason) = reason {
                assert!(
                    log.contains(&format!("1 photo skipped ({reason})")),
                    "{case}"
                );
            }
        }
    }

    fn pending_export_attachment(config: &Config, chat: &str, photo: bool) -> std::path::PathBuf {
        let root = config.sync_root();
        let slug = &build_slug_map(config, &root).unwrap()[chat];
        let room = root.join("messages").join(slug);
        std::fs::create_dir_all(&room).unwrap();
        let list = room.join("attachments.jsonl");
        let item = serde_json::json!({"message_id":"example-z", "sent_at":"2026-09-02T12:00:00Z",
            "name": (!photo).then_some("sample-z.pdf"), "count":1, "status":"pending"});
        std::fs::write(&list, format!("{item}\n")).unwrap();
        list
    }

    #[test]
    fn a_photo_cap_keeps_export_requests_pending_even_if_the_file_pass_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        config.files.photos_enabled = true;
        config.chats[0].photos_allowed = true;
        config.files.per_cycle_limit = 0;
        let dump = photo_dump(&read_dump(
            "Quiet",
            &[("Synthetic", "photo", "09:00", None)],
        ));
        std::fs::write(format!("{}.read.Quiet", client.driver().display()), dump).unwrap();
        let list = pending_export_attachment(&config, "Quiet", true);
        let before = std::fs::read(&list).unwrap();
        let report = files_shadow_cycle(dir, &config, &client, clock_ui(downloads, 0), false);
        assert_eq!((report.new, report.files_failed), (1, 1));
        assert_eq!(std::fs::read(list).unwrap(), before);
    }

    #[test]
    fn photo_skips_are_counted_once_per_room_and_not_retried() {
        for reason in [
            "per_cycle_limit",
            "room time budget",
            "unresolved input",
            "paused",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, _) = dialog_rig(dir, &[BUDDY]);
            config.files.photos_enabled = true;
            config.chats[0].photos_allowed = true;
            match reason {
                "per_cycle_limit" => config.files.per_cycle_limit = 0,
                "room time budget" => config.files.room_time_budget_secs = 1,
                _ => (),
            }
            let driver = client.driver();
            let mut dump: serde_json::Value = serde_json::from_str(&photo_dump(&read_dump(
                BUDDY,
                &[
                    ("Synthetic", "photo", "09:00", None),
                    ("Synthetic", "photo", "09:01", None),
                    ("Synthetic", "photo", "09:02", None),
                ],
            )))
            .unwrap();
            dump["photo_sha256"] = "a".repeat(64).into();
            std::fs::write(
                format!("{}.read.{BUDDY}", driver.display()),
                dump.to_string(),
            )
            .unwrap();
            std::fs::write(
                driver.with_extension("photo"),
                r#"{"error":"[PHOTO_UNKNOWN] check the menu"}"#,
            )
            .unwrap();
            let list = pending_export_attachment(&config, BUDDY, true);
            let before = std::fs::read(&list).unwrap();
            let mut rt = RuntimeInfo::default();
            let mut calls = 0;
            let report = guarded_cycle(dir, &config, &client, &mut rt, &mut |_| {
                calls += 1;
                if reason == "paused" && calls == 2 {
                    state::set_paused(dir, true).unwrap();
                }
                Ok(false)
            });
            assert_eq!(std::fs::read(&list).unwrap(), before, "{reason}");
            let uncertain = reason == "unresolved input";
            assert_eq!(report.new_messages, 3, "{reason}");
            let notes: Vec<_> = rt
                .errors
                .iter()
                .filter(|e| e.contains("photos skipped") && e.contains(reason))
                .collect();
            assert_eq!(notes.len(), 1, "{reason}: {:?}", rt.errors);
            assert!(notes[0].contains(if uncertain { "2 photos" } else { "3 photos" }));
            assert!(!notes[0].contains("Synthetic"));
            assert_eq!(report.collection_blocked, uncertain);
            if uncertain {
                std::fs::remove_file(dir.join("photo-pending.json")).unwrap();
            }
            state::set_paused(dir, false).unwrap();
            config.files.per_cycle_limit = 10;
            config.files.room_time_budget_secs = 120;
            let second = guarded_cycle(dir, &config, &client, &mut rt, &mut |_| Ok(false));
            assert_eq!(second.new_messages, 0);
            assert_eq!(
                driver_args(driver)
                    .iter()
                    .filter(|a| a.starts_with("download-photo "))
                    .count(),
                usize::from(uncertain)
            );
        }
    }

    #[test]
    fn a_photo_refusal_preserves_the_files_pass_and_the_next_room_but_uncertainty_stops() {
        for uncertain in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, _) = dialog_rig(dir, &[BUDDY, PAL]);
            config.files.photos_enabled = true;
            config.chats[0].photos_allowed = true;
            config.timezone = Some(jiff::tz::TimeZone::get("Pacific/Kiritimati").unwrap());
            let driver = client.driver();
            let mut dump: serde_json::Value = serde_json::from_str(&photo_dump(&read_dump(
                BUDDY,
                &[("Ari", "photo", "00:02", None)],
            )))
            .unwrap();
            dump["photo_sha256"] = "a".repeat(64).into();
            std::fs::write(
                format!("{}.read.{BUDDY}", driver.display()),
                dump.to_string(),
            )
            .unwrap();
            let error = if uncertain {
                "[PHOTO_UNKNOWN] menu still open"
            } else {
                "[REFUSED] photo row disappeared"
            };
            std::fs::write(
                driver.with_extension("photo"),
                serde_json::json!({"error": error}).to_string(),
            )
            .unwrap();
            let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let mut runtime = RuntimeInfo::default();
            // The undated photo is on the next day in the collection zone.
            let clock = state::parse_rfc3339("2026-10-08T10:05:00Z")
                .unwrap()
                .to_zoned_datetime(config.time_zone());
            let prior = TEST_TODAY.with(|day| day.replace(Some(clock.date())));
            TEST_READ_CLOCK.set(Some(Box::new(move || clock.clone())));
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                false,
                &mut |_| {},
                Some(Box::new(ClosingUi {
                    closed: closed.clone(),
                })),
            );
            TEST_READ_CLOCK.set(None);
            TEST_TODAY.with(|day| day.set(prior));
            let folder = config
                .sync_root()
                .join("messages")
                .join(&report.rooms[0].slug)
                .join("2026-10-09");
            assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
            assert!(filed(&config, "sent_at")
                .iter()
                .any(|at| at == "2026-10-09T00:02:00+14:00"));
            assert_eq!(
                driver_args(driver)
                    .iter()
                    .filter(|a| a.starts_with("download-photo "))
                    .count(),
                1
            );
            assert_eq!(report.files_failed, 1);
            assert_eq!(report.rooms[0].files_failed, 1);
            assert_eq!(report.collection_blocked, uncertain);
            assert_eq!(dir.join("photo-pending.json").exists(), uncertain);
            assert_eq!(crate::send_queue::dispatch_held(dir), uncertain);
            if uncertain {
                assert_eq!(opens_of(driver, PAL), 0);
                assert!(closed.borrow().is_empty());
                // An unresolved menu survives a restart and a change of consent.
                config.files.photos_enabled = false;
                let before = driver_args(driver);
                let mut restarted = RuntimeInfo::default();
                let retry = guarded_cycle(dir, &config, &client, &mut restarted, &mut |_| {
                    panic!("guard must not touch an unresolved menu")
                });
                assert!(retry.collection_blocked);
                assert_eq!(driver_args(driver), before);
                std::fs::rename(dir.join("photo-pending.json"), dir.join("reviewed.json")).unwrap();
                for rt in [&mut runtime, &mut restarted] {
                    assert!(rt.block_logged.is_some());
                    refresh_photo_review(dir, rt);
                    assert!(rt.block_logged.is_none());
                    assert!(rt.driver_block.is_none());
                }
            } else {
                assert_eq!(opens_of(driver, PAL), 1);
                assert!(report.rooms[1].read > 0);
                assert!(closed.borrow().iter().any(|name| name == BUDDY));
                assert!(runtime.errors.iter().any(|line| line.contains(error)));
            }
        }
    }

    #[test]
    fn undated_photo_waits_for_a_time_without_advancing_the_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        let read = |time: &str| {
            write_photo_dump(
                dir,
                &read_dump(
                    RETRY_ROOM,
                    &[
                        ("Ari", "photo", time, None),
                        ("Ari", "later", "09:00", Some("2026-09-02")),
                    ],
                ),
            );
            retry_cycle(dir, &config, &client)
        };
        let first = read("");
        assert_eq!((first.read, first.new), (1, 1));
        assert_eq!(filed_texts(&config), ["later"]);
        assert_eq!(
            DedupeStore::load(dir).unwrap().high_water[RETRY_ROOM],
            "2026-09-02T09:00:00+09:00"
        );
        let labelled = read("09:30");
        // A later dated row now anchors the read. Even a newly visible
        // label above that anchor does not make the old photo new.
        assert_eq!((labelled.read, labelled.new), (2, 0));
        assert_eq!(filed_texts(&config), ["later"]);
        // A timed photo on a first read is still eligible.
        let fresh = tempfile::tempdir().unwrap();
        let (fresh_config, fresh_client) = retry_rig(fresh.path());
        std::fs::copy(
            dir.join("read-dump.json"),
            fresh.path().join("read-dump.json"),
        )
        .unwrap();
        assert_eq!(
            retry_cycle(fresh.path(), &fresh_config, &fresh_client).new,
            2
        );
        assert_eq!(filed_texts(&fresh_config), ["", "later"]);
        assert_eq!(
            retry_cycle(fresh.path(), &fresh_config, &fresh_client).new,
            0
        );
    }

    #[test]
    fn photo_rollout_resumes_with_the_failed_photo() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        assert_eq!(retry_cycle(dir, &config, &client).new, 2);
        let dump = read_dump(
            RETRY_ROOM,
            &[
                ("Ari", "photo", "08:30", Some("2026-09-02")),
                ("Ari", "photo", "", Some("2026-09-03")),
                ("", "photo", "", None),
                ("", "photo", "09:30", None),
                ("Ari", "later", "10:00", Some("2026-09-04")),
            ],
        );
        write_photo_dump(dir, &dump);
        let blocked = block_day(&config, "2026-09-03");
        let first = retry_cycle(dir, &config, &client);
        assert_eq!((first.read, first.new), (5, 0));
        std::fs::remove_file(blocked).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 4);
        assert_eq!(
            filed(&config, "sender")
                .iter()
                .filter(|v| *v == "Ari")
                .count(),
            4
        );
        assert_eq!(
            filed(&config, "sent_at")
                .iter()
                .filter(|v| v.starts_with("2026-09-03T09:30"))
                .count(),
            3
        );
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
    }

    #[test]
    fn photo_ids_survive_an_estimated_date_and_a_sliding_full_window() {
        let photo = RawMessage {
            author: "Ari".into(),
            has_image: true,
            image_count: 1,
            time_raw: "09:30".into(),
            ..Default::default()
        };
        let mut window = vec![photo.clone(); crate::config::MAX_READ_LIMIT as usize];
        window[1].image_count = 2;
        window[2].time_raw = "9:30 AM".into();
        let ids = |rows: &[RawMessage], day| {
            rows.iter()
                .zip(occurrence_counts(rows))
                .map(|(raw, n)| {
                    let msg =
                        kakao::build_envelope("Test", "test", raw, &day, n, kakao::ENGINE_NATIVE)
                            .message;
                    assert!(msg.text.is_empty() && msg.sent_at_estimated);
                    assert_eq!(msg.attachments.len(), raw.image_count as usize);
                    assert!(msg.attachments.iter().all(|a| a.kind == "photo"));
                    msg.id
                })
                .collect::<std::collections::HashSet<_>>()
        };
        let now = crate::state::now_local();
        let before = ids(&window, now.clone());
        assert_eq!(before.len(), window.len());
        assert_eq!(&occurrence_counts(&window)[..3], &[1, 1, 2]);
        window.remove(0);
        window.push(RawMessage {
            time_raw: "09:31".into(),
            ..photo
        });
        let after = ids(&window, now + jiff::Span::new().days(1));
        assert_eq!(after.difference(&before).count(), 1);
    }

    const CLOCK_DAY: &str = "2026-09-02";
    const CLOCK_READ: &str = "2026-10-05T12:34:00+09:00";

    fn clock_rig(dir: &Path) -> (Config, KakaoClient) {
        let (mut config, client) = window_rig(dir);
        config.test_now = Some(state::parse_rfc3339(CLOCK_READ).unwrap());
        (config, client)
    }

    #[test]
    fn missing_clock_rechecks_the_day_without_remembering_the_match() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        show_rows(dir, &[row("sample-a", "14:20", Some(CLOCK_DAY))]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        let ids = filed(&config, "id");
        let before = DedupeStore::load(dir).unwrap();
        show_rows(dir, &[row("sample-a", "", Some(CLOCK_DAY))]);
        for _ in 0..3 {
            let result = retry_cycle(dir, &config, &client);
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!(result.new, 0);
            assert_eq!(filed(&config, "id"), ids);
            let after = DedupeStore::load(dir).unwrap();
            assert_eq!(after.rings, before.rings);
            assert_eq!(after.high_water, before.high_water);
        }
        let restarted = KakaoClient::new(dir.join("agent-kakao-driver"));
        assert_eq!(retry_cycle(dir, &config, &restarted).new, 0);
        // An undated key for the match would hide this later message.
        show_rows(dir, &[row("sample-a", "", Some("2026-09-03"))]);
        assert_eq!(retry_cycle(dir, &config, &restarted).new, 1);
        assert_eq!(
            filed(&config, "sent_at"),
            ["2026-09-02T14:20:00+09:00", CLOCK_READ]
        );
    }

    #[test]
    fn missing_clock_in_a_full_window_matches_a_stored_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        let limit = config.read_limit as usize;
        let mut view = rows(0, limit - 1, "12:00", "2026-09-01");
        let prefix = "x".repeat(500);
        view.push(row(&format!("{prefix} tail"), "14:20", Some(CLOCK_DAY)));
        show_rows(dir, &view);
        assert_eq!(retry_cycle(dir, &config, &client).new, limit);
        let ids = filed(&config, "id");

        view[limit - 1] = row(&format!("{prefix}…"), "", Some(CLOCK_DAY));
        let mut dump: serde_json::Value = serde_json::from_str(&dump_of(&view)).unwrap();
        let items = dump["rows"][2 * limit - 1]["items"].as_array_mut().unwrap();
        let y = items[1]["frame"]["y"].as_u64().unwrap() + 40;
        items.push(serde_json::json!({"role":"AXButton","frame":{"x":80,"y":y,"w":240,"h":34}}));
        std::fs::write(dir.join("read-dump.json"), dump.to_string()).unwrap();
        for _ in 0..3 {
            let result = retry_cycle(dir, &config, &client);
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!((result.read, result.new), (limit, 0));
            assert_eq!(filed(&config, "id"), ids);
        }
        assert_eq!(expand_calls(&dir.join("agent-kakao-driver")), 0);
    }

    #[test]
    fn missing_clock_after_a_failed_ring_save_uses_the_original_envelope() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        show_rows(dir, &[row("sample-b", "14:20", Some(CLOCK_DAY))]);
        let state = dir.join("dedupe.json");
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| std::fs::create_dir(&state).unwrap(),
            None,
        );
        assert_eq!(report.new_messages, 1);
        assert_eq!(log_count(dir, "cannot persist dedupe store"), 1);
        std::fs::remove_dir(state).unwrap();
        let original = filed(&config, "id");
        show_rows(dir, &[row("sample-b", "", Some(CLOCK_DAY))]);
        for _ in 0..3 {
            let result = retry_cycle(dir, &config, &client);
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!(result.new, 0);
            assert_eq!(filed(&config, "id"), original);
            assert_eq!(DedupeStore::load(dir).unwrap().ring_len(RETRY_ROOM), 0);
        }
    }

    #[test]
    fn missing_clock_twins_use_only_one_known_copy_each() {
        for copies in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = clock_rig(dir);
            let mut known = vec![row("sample-c", "14:20", Some(CLOCK_DAY))];
            if copies == 2 {
                known.push(row("sample-c", "14:35", None));
            }
            show_rows(dir, &known);
            assert_eq!(retry_cycle(dir, &config, &client).new, copies);
            let twins = [
                row("sample-c", "", Some(CLOCK_DAY)),
                row("sample-c", "", None),
                row("sample-c", "", None),
            ];
            show_rows(dir, &twins[..copies + 1]);
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            assert_eq!(filed_texts(&config).len(), copies + 1);
        }
    }

    #[test]
    fn missing_clock_remembered_first_row_consumes_the_known_copy() {
        for corrected in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = clock_rig(dir);
            let text = "sample-r";
            if !corrected {
                show_rows(dir, &[row(text, "14:20", Some(CLOCK_DAY))]);
                assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            }
            // An earlier read without a date has already remembered #1.
            show_rows(dir, &[row(text, "", None)]);
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            let before = filed(&config, "id");
            if corrected {
                write_test_time(
                    &clock_room(&config),
                    &before[0],
                    "2026-09-02T14:20:00+09:00",
                );
            }
            show_rows(dir, &[row(text, "", Some(CLOCK_DAY)), row(text, "", None)]);
            let result = retry_cycle(dir, &config, &client);
            assert_eq!((result.read, result.new), (2, 1), "correction {corrected}");
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            assert_eq!(filed(&config, "id").len(), before.len() + 1);
        }
    }

    #[test]
    fn missing_clock_above_the_window_consumes_the_known_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client) = clock_rig(dir);
        config.read_limit = 1;
        let text = "sample-s";
        show_rows(dir, &[row(text, "14:20", Some(CLOCK_DAY))]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        // The driver returned both rows, but only the last may be filed.
        show_rows(dir, &[row(text, "", Some(CLOCK_DAY)), row(text, "", None)]);
        let result = retry_cycle(dir, &config, &client);
        assert_eq!((result.read, result.new), (2, 1));
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        assert_eq!(
            filed(&config, "sent_at"),
            ["2026-09-02T14:20:00+09:00", CLOCK_READ]
        );
    }

    #[test]
    fn missing_clock_on_a_new_message_keeps_the_read_time_and_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        show_rows(dir, &[row("sample-d", "", Some(CLOCK_DAY))]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        assert_eq!(filed(&config, "sent_at"), [CLOCK_READ]);
        assert_eq!(
            DedupeStore::load(dir).unwrap().high_water[RETRY_ROOM],
            CLOCK_READ
        );
        let room = clock_room(&config);
        let file = std::fs::read_dir(room.join("2026-10-05"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["message"]["sent_at_estimated"], true);
        show_rows(dir, &[row("sample-d", "14:20", Some(CLOCK_DAY))]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        assert_eq!(filed(&config, "sent_at"), [CLOCK_READ]);
    }

    fn clock_room(config: &Config) -> std::path::PathBuf {
        let bus = config.sync_root();
        bus.join("messages")
            .join(&build_slug_map(config, &bus).unwrap()[RETRY_ROOM])
    }

    #[test]
    fn missing_clock_uses_only_explicit_known_times_or_a_verified_correction() {
        for (estimated, correction, expected) in [
            (Some(true), false, 1),
            (None, false, 1),
            (None, true, 1),
            (Some(true), true, 0),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = clock_rig(dir);
            let date = if correction { "2026-09-05" } else { CLOCK_DAY };
            show_rows(dir, &[row("sample-e", "09:42", Some(date))]);
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            let room = clock_room(&config);
            let file = std::fs::read_dir(room.join(date))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut data: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let msg = &mut data["message"];
            if let Some(flag) = estimated {
                msg["sent_at_estimated"] = flag.into();
            } else {
                msg.as_object_mut().unwrap().remove("sent_at_estimated");
            }
            if correction {
                // Midnight local time on the separator date. Neither the
                // original folder nor the UTC date identifies the right day.
                write_test_time(&room, msg["id"].as_str().unwrap(), "2026-09-01T15:00:00Z");
            }
            let original = data.to_string();
            std::fs::write(&file, &original).unwrap();
            show_rows(dir, &[row("sample-e", "", Some(CLOCK_DAY))]);
            let result = retry_cycle(dir, &config, &client);
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!(
                result.new, expected,
                "{estimated:?}, correction {correction}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        }
    }

    #[test]
    fn missing_clock_requires_the_separator_same_sender_and_same_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        let show = |rows: &[(&str, &str, &str, Option<&str>)]| {
            std::fs::write(dir.join("read-dump.json"), read_dump(RETRY_ROOM, rows)).unwrap()
        };
        let day = Some(CLOCK_DAY);
        show(&[
            ("Sample A", "undated", "14:20", day),
            ("Sample A", "different author", "14:21", day),
            ("Sample A", "same words", "14:22", day),
            ("Sample A", "sample-f", "14:23", day),
        ]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 4);
        show(&[
            ("Sample A", "undated", "", None),
            ("Sample B", "different author", "", day),
            ("Sample A", "same  words", "", day),
            ("Sample   A", "sample-f", "", day),
        ]);
        let result = retry_cycle(dir, &config, &client);
        assert_eq!(result.new, 3);
        let texts = filed_texts(&config);
        assert_eq!(texts.iter().filter(|s| *s == "sample-f").count(), 1);
        assert!(texts.contains(&"same  words".into()));
    }

    #[test]
    fn missing_clock_history_is_read_only_for_needed_days_and_unseen_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = clock_rig(dir);
        let room = clock_room(&config);
        let day = room.join(CLOCK_DAY);
        std::fs::create_dir_all(&day).unwrap();
        let broken = day.join("100000-1234abcd.json");
        std::fs::write(&broken, "broken-synthetic").unwrap();
        show_rows(dir, &[row("sample-g", "", Some("2026-09-03"))]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        // This key is now in the ring. Do not inspect the bad day.
        show_rows(dir, &[row("sample-g", "", Some(CLOCK_DAY))]);
        let remembered = retry_cycle(dir, &config, &client);
        assert_eq!(remembered.new, 0);
        assert!(remembered.error.is_none());
        show_rows(dir, &[row("sample-h", "", Some(CLOCK_DAY))]);
        let mut runtime = RuntimeInfo::default();
        recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert_storage_failure(dir, &config, &runtime, "cannot verify existing message");
        assert_eq!(
            std::fs::read_to_string(&broken).unwrap(),
            "broken-synthetic"
        );
        std::fs::remove_file(broken).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
    }

    #[test]
    fn missing_clock_links_the_file_to_the_stored_id_and_logs_only_structure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client) = clock_rig(dir);
        let filename = "notes-0.pdf";
        let file = row(filename, "15:13", Some(CLOCK_DAY));
        let mut dump: serde_json::Value =
            serde_json::from_str(&dump_of(std::slice::from_ref(&file))).unwrap();
        let items = dump["rows"][1]["items"].as_array_mut().unwrap();
        items[1]["role"] = "AXStaticText".into();
        items.push(serde_json::json!({"role":"AXButton","title":"Save"}));
        let read = dir.join("read-dump.json");
        std::fs::write(&read, dump.to_string()).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        let original = filed(&config, "id");

        let label = &mut dump["rows"][1]["items"][2];
        label["value"] = "Edited".into();
        label["frame"]["w"] = 37.into();
        std::fs::write(&read, dump.to_string()).unwrap();
        let downloads = dir.join("downloads");
        std::fs::create_dir(&downloads).unwrap();
        config.chats[0].files_allowed = true;
        config.files.enabled = true;
        config.files.download_dir = Some(downloads.display().to_string());
        let result = files_shadow_cycle(dir, &config, &client, clock_ui(downloads, 1), false);
        assert_eq!((result.new, result.files), (0, 1), "{result:?}");
        let manifest =
            std::fs::read_to_string(config.sync_root().join("media/captured.jsonl")).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(saved["message_id"], original[0]);
        assert_eq!(filed(&config, "id"), original);

        let logs = std::fs::read_to_string(dir.join("relay.log")).unwrap();
        let mut lines = logs
            .lines()
            .filter(|line| line.contains("native read: missing_time="));
        let summary = lines.next().unwrap();
        assert!(lines.next().is_none());
        assert!(summary.contains("missing_time=1 known_date=1"));
        assert!(summary.contains("len=6 size=37x14 known=true"));
        for private in [file.0.as_str(), filename, "Edited", RETRY_ROOM, CLOCK_DAY] {
            assert!(!summary.contains(private));
        }
    }

    #[test]
    fn missing_clock_never_claims_the_copy_used_by_a_timed_row() {
        for (corrected, lost_ring) in [(false, true), (true, true), (true, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = clock_rig(dir);
            let sample = row("sample-m", "14:20", Some(CLOCK_DAY));
            if corrected {
                // An older estimate with a readable clock but no date.
                // Only the time record can identify its dated occurrence.
                show_rows(dir, &[row("sample-m", "14:20", None)]);
            } else {
                show_rows(dir, std::slice::from_ref(&sample));
            }
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            if corrected {
                write_test_time(
                    &clock_room(&config),
                    &filed(&config, "id")[0],
                    "2026-09-02T14:20:00+09:00",
                );
            }
            std::fs::remove_file(dir.join("dedupe.json")).unwrap();
            if !lost_ring {
                // Learn the dated ID so it becomes the next read's anchor.
                show_rows(dir, std::slice::from_ref(&sample));
                assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            }
            show_rows(dir, &[sample, row("sample-m", "", Some(CLOCK_DAY))]);
            let result = retry_cycle(dir, &config, &client);
            assert_eq!(result.new, 1, "correction {corrected}");
            assert_eq!(filed_texts(&config).len(), 2);
        }
    }

    fn write_test_time(room: &Path, id: &str, sent: &str) {
        let time = serde_json::json!({
            "schema":"kakao-time/v1", "message_id":id,
            "sent_at":sent, "precision":"minute",
            "source":kakao::ENGINE_EXPORT, "recorded_at":CLOCK_READ,
        });
        std::fs::write(room.join("times.jsonl"), format!("{time}\n")).unwrap();
    }

    #[test]
    fn published_messages_survive_a_failed_dedupe_save_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        let state = dir.join("dedupe.json");
        // Introduce the write failure after loading a missing file. A
        // directory already present at load time must block collection.
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| std::fs::create_dir(&state).unwrap(),
            None,
        );
        assert_eq!(report.new_messages, 2);
        assert_eq!(log_count(dir, "cannot persist dedupe store"), 1);
        let originals = filed(&config, "captured_at");
        std::fs::remove_dir(&state).unwrap();
        for _ in 0..2 {
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            assert_eq!(filed(&config, "captured_at"), originals);
            let store = DedupeStore::load(dir).unwrap();
            assert_eq!(store.ring_len(RETRY_ROOM), 4);
            assert_eq!(store.high_water[RETRY_ROOM], "2026-09-02T09:00:00+09:00");
        }
    }

    fn assert_storage_failure(dir: &Path, config: &Config, runtime: &RuntimeInfo, detail: &str) {
        let room = &runtime.room_counts[0];
        let error = room
            .error
            .as_deref()
            .expect("storage failure must fail the room");
        assert!(error.contains(detail), "{error}");
        let failing = RoomsFailing::load(dir);
        let blocker = failing.rooms[&room.slug].blocker.as_ref().unwrap();
        assert!(error.starts_with(&blocker.detail));
        assert!(error.ends_with(blocker.cause.step()));
        assert_eq!(
            serde_json::to_value(blocker.cause).unwrap(),
            "message_storage_failed"
        );
        let entry = cycle_record(config).last_ended;
        assert_eq!(summary(&entry), (CycleOutcome::Completed, 0, 1, room.new));
        let beat = heartbeat(config, dir, runtime);
        assert_eq!(beat["rooms_failing"][0]["slug"], room.slug);
        assert_eq!(beat["rooms"][0]["error"], error);
        assert_eq!(
            beat["last_cycle_summary"]["causes"],
            serde_json::json!({"message_storage_failed": 1})
        );
    }

    #[test]
    fn a_conflicting_file_is_neither_counted_nor_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        assert_eq!(retry_cycle(dir, &config, &client).new, 2);
        let root = config.sync_root();
        let day = root
            .join("messages")
            .join(&build_slug_map(&config, &root).unwrap()[RETRY_ROOM])
            .join("2026-09-01");
        let path = std::fs::read_dir(day)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let id = saved["message"]["id"].as_str().unwrap();
        saved["message"]["id"] = format!("{}different", &id[..15]).into();
        let conflict = saved.to_string();
        std::fs::write(&path, &conflict).unwrap();
        std::fs::remove_file(dir.join("dedupe.json")).unwrap();
        let mut runtime = RuntimeInfo::default();
        let entry = recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert_eq!(entry.new_messages, 0);
        assert_storage_failure(
            dir,
            &config,
            &runtime,
            "another message occupies the same path",
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), conflict);
        assert_eq!(DedupeStore::load(dir).unwrap().ring_len(RETRY_ROOM), 0);
        std::fs::remove_file(path).unwrap();
        let retry = recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert_eq!(summary(&retry), (CycleOutcome::Completed, 1, 0, 1));
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        assert!(runtime.last_cycle_summary.unwrap().causes.is_empty());
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
    }

    #[test]
    fn an_estimate_on_another_date_survives_corrupt_dedupe_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client) = retry_rig(dir);
        let show = |items: &[(&str, &str, &str, Option<&str>)]| {
            std::fs::write(dir.join("read-dump.json"), read_dump(RETRY_ROOM, items)).unwrap();
        };
        let previous = ("Ari", "estimated", "09:00", None);
        show(&[previous]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        // Move the capture to an earlier inferred day without changing its ID.
        let root = config.sync_root();
        let room = root
            .join("messages")
            .join(&build_slug_map(&config, &root).unwrap()[RETRY_ROOM]);
        let day = std::fs::read_dir(&room)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let file = std::fs::read_dir(&day)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(data["message"]["sent_at_estimated"], true);
        data["message"]["sent_at"] = "2001-01-01T09:00:00+09:00".into();
        std::fs::write(&file, data.to_string()).unwrap();
        let original = room.join("2001-01-01");
        let original_file = original.join(file.file_name().unwrap());
        std::fs::rename(day, original).unwrap();
        config.timezone = Some(jiff::tz::TimeZone::get("America/New_York").unwrap());
        std::fs::write(dir.join("dedupe.json"), "broken").unwrap();
        show(&[previous, ("Ari", "different", "09:00", None)]);
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        assert_eq!(filed_texts(&config), ["different", "estimated"]);
        assert_eq!(
            std::fs::read_to_string(original_file).unwrap(),
            data.to_string()
        );
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
    }

    #[test]
    fn pipe_pair_survives_a_failed_write_and_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        let day = "2026-09-11";
        let pair = [
            ("A|B", "C", "09:25", Some(day)),
            ("A", "B|C", "09:25", Some(day)),
        ];
        std::fs::write(dir.join("read-dump.json"), read_dump(RETRY_ROOM, &pair)).unwrap();
        let blocked = block_day(&config, day);
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        assert!(DedupeStore::load(dir)
            .unwrap()
            .resume
            .contains_key(RETRY_ROOM));
        std::fs::remove_file(blocked).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 2);
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        std::fs::remove_file(dir.join("dedupe.json")).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        assert_eq!(filed_texts(&config), ["B|C", "C"]);
    }

    #[test]
    fn pipe_pair_only_reuses_the_matching_old_envelope() {
        let day = Some("2026-09-11");
        let dated = "f8b792382507f19562ea732c11b607487734532b108df8e5f38c4b2277f6e2f8";
        let estimate = "0c0f25095ba829a446f211e610a35f4adba5d2c6007ba58ac2692868411cf220";
        for (date, author, body, hash) in [
            (day, "A|B", "C", dated),
            (day, "A", "B|C", dated),
            (None, "A", "B|C", estimate),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = retry_rig(dir);
            let bus = config.sync_root();
            let slug = &build_slug_map(&config, &bus).unwrap()[RETRY_ROOM];
            let mut old = kakao::build_envelope(
                RETRY_ROOM,
                slug,
                &RawMessage {
                    author: author.into(),
                    body: body.into(),
                    time_raw: "09:25".into(),
                    date: date.map(str::to_owned),
                    ..Default::default()
                },
                &"2001-01-01T12:00:00+09:00"
                    .parse::<jiff::Timestamp>()
                    .unwrap()
                    .to_zoned_datetime(crate::state::kst()),
                1,
                kakao::ENGINE_NATIVE,
            );
            old.message.id = format!("sha256:{hash}");
            let path = write_envelope(&bus, &old).unwrap();
            let original = std::fs::read(&path).unwrap();
            let mut store = DedupeStore::load(dir).unwrap();
            store.record(RETRY_ROOM, hash);
            store.record(RETRY_ROOM, estimate);
            store.observe_high_water(RETRY_ROOM, &old.message.sent_at);
            store.save(dir).unwrap();
            let pair = [("A|B", "C", "09:25", date), ("A", "B|C", "09:25", date)];
            std::fs::write(dir.join("read-dump.json"), read_dump(RETRY_ROOM, &pair)).unwrap();
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            std::fs::remove_file(dir.join("dedupe.json")).unwrap();
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
            assert_eq!(filed_texts(&config), ["B|C", "C"]);
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
    }

    /// A message whose write fails on one cycle is written on
    /// the next, and its hash enters the ring only then.
    #[test]
    fn a_failed_write_is_retried_on_the_next_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = retry_rig(tmp.path());
        // A file where `messages/` should be: every envelope write fails.
        let messages = config.sync_root().join("messages");
        std::fs::write(&messages, b"").unwrap();

        let mut runtime = RuntimeInfo::default();
        recorded_cycle(tmp.path(), &config, &client, &mut runtime, &mut |_| {
            Ok(false)
        });
        let failed = &runtime.room_counts[0];
        assert_eq!((failed.read, failed.new), (2, 0));
        assert_storage_failure(tmp.path(), &config, &runtime, "cannot create");
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.ring_len(RETRY_ROOM), 0);
        assert!(!store.high_water.contains_key(RETRY_ROOM));

        std::fs::remove_file(&messages).unwrap();
        let retried = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((retried.read, retried.new), (2, 2));
        let cleared = RoomsFailing::load(tmp.path());
        assert!(cleared.rooms.is_empty());
        assert_eq!(cleared.resolved[&retried.slug].read, 2);
        assert_eq!(
            DedupeStore::load(tmp.path()).unwrap().ring_len(RETRY_ROOM),
            4
        );

        // Filed now, so a third cycle has nothing new.
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 0);
    }

    #[test]
    fn repeated_storage_failures_escalate_once_and_keep_the_partial_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        let newer = block_day(&config, "2026-09-02");
        let mut runtime = RuntimeInfo::default();
        for date in 1..=4 {
            let report = december_cycle(
                dir,
                &config,
                &client,
                &mut runtime,
                date,
                "scheduled",
                false,
            );
            assert_eq!(report.new_messages, usize::from(date == 1));
            assert_storage_failure(dir, &config, &runtime, "cannot create");
            let failed = RoomsFailing::load(dir);
            let room = &failed.rooms[&report.rooms[0].slug];
            assert_eq!(room.nights, Some(date as u32));
            assert_eq!(room.escalated_at.is_some(), date >= 3);
            if date == 2 {
                // An incomplete retry between failed nights must neither
                // advance the alert nor reset progress towards it.
                let path = dir.join("read-dump.json");
                let original = std::fs::read(&path).unwrap();
                let mut partial: serde_json::Value = serde_json::from_slice(&original).unwrap();
                partial["ready"] = false.into();
                std::fs::write(&path, partial.to_string()).unwrap();
                let deferred =
                    recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
                assert_eq!(summary(&deferred), (CycleOutcome::Completed, 1, 0, 0));
                assert_eq!(RoomsFailing::load(dir), failed);
                std::fs::write(path, original).unwrap();
            }
            assert!(DedupeStore::load(dir)
                .unwrap()
                .resume
                .contains_key(RETRY_ROOM));
        }
        assert_eq!(log_count(dir, "escalated "), 1);
        std::fs::remove_file(newer).unwrap();
        let retry = recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
        assert_eq!(summary(&retry), (CycleOutcome::Completed, 1, 0, 1));
        assert!(RoomsFailing::load(dir).rooms.is_empty());
        assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
        assert_eq!(retry_cycle(dir, &config, &client).new, 0);
    }

    #[test]
    fn an_empty_read_cannot_resolve_an_undated_storage_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = retry_rig(dir);
        let path = dir.join("read-dump.json");
        let undated = read_dump(RETRY_ROOM, &[("Ari", "estimated", "09:00", None)]);
        std::fs::write(&path, &undated).unwrap();
        let messages = config.sync_root().join("messages");
        std::fs::write(&messages, b"").unwrap();
        let failed = retry_cycle(dir, &config, &client);
        assert!(failed.error.is_some());
        assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
        let before = RoomsFailing::load(dir);
        assert!(before.rooms.contains_key(&failed.slug));
        std::fs::remove_file(messages).unwrap();

        // Leave only the two date separators in the transcript.
        let mut empty: serde_json::Value = serde_json::from_str(&read_dump(
            RETRY_ROOM,
            &[("Ari", "first", "09:00", Some("2026-09-01"))],
        ))
        .unwrap();
        empty["rows"].as_array_mut().unwrap().remove(1);
        empty["rows"][1]["index"] = 1.into();
        std::fs::write(&path, empty.to_string()).unwrap();
        let waiting = retry_cycle(dir, &config, &client);
        assert!(waiting.error.is_none() && waiting.read == 0);
        assert_eq!(RoomsFailing::load(dir), before);

        std::fs::write(path, undated).unwrap();
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        assert!(RoomsFailing::load(dir).rooms.is_empty());
    }

    #[test]
    fn incomplete_transcripts_preserve_same_minute_resume() {
        for empty in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client) = retry_rig(dir);
            // The prior day supplied the legacy key for the second row.
            show_rows(dir, &rows(1, 2, "09:00", "2026-09-01"));
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            let view = rows(0, 3, "09:00", "2026-09-02");
            // Block just the second envelope, so the mark advances to
            // its minute and the third row cannot be written yet.
            show_rows(dir, &view);
            let dump = crate::native::parse_dump(&dump_of(&view)).unwrap();
            let output = crate::native::extract_messages(&dump, 30);
            let envelope = kakao::build_envelope(
                RETRY_ROOM,
                &build_slug_map(&config, &config.sync_root()).unwrap()[RETRY_ROOM],
                &output.messages[1],
                &state::now_local(),
                1,
                kakao::ENGINE_NATIVE,
            );
            let blocked = envelope_path(&config.sync_root(), &envelope);
            std::fs::create_dir_all(&blocked).unwrap();
            assert_eq!(retry_cycle(dir, &config, &client).new, 1);
            std::fs::remove_dir(blocked).unwrap();
            let point = DedupeStore::load(dir).unwrap().resume[RETRY_ROOM].clone();
            let before = RoomsFailing::load(dir);
            let slug = &envelope.message.room_slug;
            let pending = before.rooms[slug].blocker.as_ref().unwrap();
            assert_eq!(pending.cause, kakao::BlockerCause::MessageStorageFailed);

            let mut partial: serde_json::Value =
                serde_json::from_str(&dump_of(&view[2..])).unwrap();
            if empty {
                partial["rows"].as_array_mut().unwrap().remove(1);
                partial["rows"][1]["index"] = 1.into();
            } else {
                partial["ready"] = false.into();
            }
            std::fs::write(dir.join("read-dump.json"), partial.to_string()).unwrap();
            let mut runtime = RuntimeInfo::default();
            let entry = recorded_cycle(dir, &config, &client, &mut runtime, &mut |_| Ok(false));
            assert_eq!(summary(&entry), (CycleOutcome::Completed, 1, 0, 0));
            assert_eq!(RoomsFailing::load(dir), before);
            let beat = heartbeat(&config, dir, &runtime);
            assert_eq!(beat["rooms_failing"][0]["slug"], slug.as_str());
            assert_eq!(beat["last_cycle_summary"]["rooms_failed"], 0);
            assert!(runtime
                .last_cycle_summary
                .as_ref()
                .unwrap()
                .causes
                .is_empty());
            let incomplete = &runtime.room_counts[0];
            assert!(incomplete.error.is_none());
            assert_eq!(incomplete.read, usize::from(!empty));
            assert_eq!(incomplete.new, 0);
            assert_eq!(
                DedupeStore::load(dir).unwrap().resume[RETRY_ROOM].key,
                point.key
            );

            show_rows(dir, &view);
            assert_eq!(retry_cycle(dir, &config, &client).new, 2);
            let after = RoomsFailing::load(dir);
            assert!(after.rooms.is_empty());
            assert_eq!(after.resolved[slug].blocked_since, pending.first_seen);
            assert_eq!(after.resolved[slug].read, view.len());
            assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
            assert_eq!(retry_cycle(dir, &config, &client).new, 0);
        }
    }

    #[test]
    fn failed_write_stops_the_batch_and_persists_the_resume_point() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = retry_rig(tmp.path());
        let older_day = block_day(&config, "2026-09-01");
        let first = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((first.read, first.new), (2, 0));
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.ring_len(RETRY_ROOM), 0);
        assert!(!store.high_water.contains_key(RETRY_ROOM));
        assert_eq!(store.resume[RETRY_ROOM].mark, "");
        std::fs::remove_file(&older_day).unwrap();
        let second = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((second.read, second.new), (2, 2));
        assert_eq!(std::fs::read_dir(&older_day).unwrap().count(), 1);
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.ring_len(RETRY_ROOM), 4);
        assert!(store.resume.is_empty());
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 0);
    }

    /// Once the failed older message is written, the mark is at the
    /// newest written message, not held back at the retried one.
    #[test]
    fn the_mark_ends_at_the_newest_written_message_after_a_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = retry_rig(tmp.path());
        let older_day = block_day(&config, "2026-09-01");
        retry_cycle(tmp.path(), &config, &client);
        std::fs::remove_file(&older_day).unwrap();
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 2);
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.high_water[RETRY_ROOM], "2026-09-02T09:00:00+09:00");
    }

    #[test]
    fn folded_hour_replay_keeps_order_after_a_write_failure_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client) = retry_rig(dir);
        let zone = jiff::tz::TimeZone::get("America/New_York").unwrap();
        config.timezone = Some(zone.clone());
        let cycle = |at: &str| {
            let clock = state::parse_rfc3339(at)
                .unwrap()
                .to_zoned_datetime(zone.clone());
            TEST_READ_CLOCK.set(Some(Box::new(move || clock.clone())));
            let count = retry_cycle(dir, &config, &client);
            TEST_READ_CLOCK.set(None);
            count
        };
        let messages = [
            ("A", "before", "01:55", Some("2026-11-01")),
            ("A", "after", "01:05", Some("2026-11-01")),
        ];
        let dump = dir.join("read-dump.json");
        std::fs::write(&dump, read_dump(RETRY_ROOM, &messages[..1])).unwrap();
        assert_eq!(cycle("2026-11-01T01:56:00-04:00").new, 1);
        std::fs::write(&dump, read_dump(RETRY_ROOM, &messages)).unwrap();
        assert_eq!(cycle("2026-11-01T01:10:00-05:00").new, 1);
        assert_eq!(cycle("2026-11-02T08:10:00-05:00").new, 0);
        assert_eq!(
            filed(&config, "sent_at"),
            ["2026-11-01T01:05:00-05:00", "2026-11-01T01:55:00-04:00"]
        );
        assert_eq!(
            DedupeStore::load(dir).unwrap().high_water[RETRY_ROOM],
            "2026-11-01T01:05:00-05:00"
        );

        // The next local day starts with a failed write. Every pass
        // reloads the dedupe file and the full transcript from disk.
        let window = crate::config::MAX_READ_LIMIT as usize;
        let bodies: Vec<_> = (0..window).map(|i| format!("after-{i}")).collect();
        let rows: Vec<_> = bodies
            .iter()
            .map(|s| ("A", s.as_str(), "00:01", Some("2026-11-03")))
            .collect();
        std::fs::write(dump, read_dump(RETRY_ROOM, &rows)).unwrap();
        let blocked = block_day(&config, "2026-11-03");
        let failed = cycle("2026-11-03T00:02:00-05:00");
        assert!(failed.error.is_some());
        assert_eq!(failed.new, 0);
        std::fs::remove_file(blocked).unwrap();
        assert_eq!(cycle("2026-11-03T01:00:00-05:00").new, window);
        assert_eq!(cycle("2026-11-04T01:00:00-05:00").new, 0);
        assert_filed_once(&config);
    }

    /// Resume the whole batch after the first write fails, then force eviction.
    #[test]
    fn the_largest_read_window_never_refiles_after_a_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = retry_rig(tmp.path());
        let window = crate::config::MAX_READ_LIMIT as usize;
        // m0 alone on 2026-08-31, so its day can be blocked; the rest share
        // 2026-09-01 (their `sent_at` then equals the mark, like an estimate
        // would: not suppressed).
        let message = |i: usize| {
            let date = if i == 0 { "2026-08-31" } else { "2026-09-01" };
            ("Hana Seo", format!("m{i}"), "09:00", Some(date))
        };
        // The read returns the last `window` messages before `end`.
        let show = |end: usize| {
            let messages: Vec<(String, String, String, Option<String>)> =
                (end.saturating_sub(window)..end)
                    .map(|i| {
                        let (author, body, time, date) = message(i);
                        (
                            author.to_string(),
                            body,
                            time.to_string(),
                            date.map(str::to_string),
                        )
                    })
                    .collect();
            let refs: Vec<(&str, &str, &str, Option<&str>)> = messages
                .iter()
                .map(|(a, b, t, d)| (a.as_str(), b.as_str(), t.as_str(), d.as_deref()))
                .collect();
            std::fs::write(
                tmp.path().join("read-dump.json"),
                read_dump(RETRY_ROOM, &refs),
            )
            .unwrap();
        };
        show(window);
        let failed_day = block_day(&config, "2026-08-31");

        let first = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((first.read, first.new), (window, 0));
        std::fs::remove_file(&failed_day).unwrap();
        let retried = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((retried.read, retried.new), (window, window));
        assert_eq!(std::fs::read_dir(&failed_day).unwrap().count(), 1);

        let arrivals = RING_CAPACITY / 2 - window + 2;
        for end in window + 1..=window + arrivals {
            show(end);
            let arrival = retry_cycle(tmp.path(), &config, &client);
            assert_eq!(arrival.new, 1, "cycle that adds m{}", end - 1);
            let quiet = retry_cycle(tmp.path(), &config, &client);
            assert_eq!(quiet.new, 0, "quiet cycle after m{}", end - 1);
        }
    }

    /// A hash the mark suppresses is recorded. An undated
    /// message's `sent_at` is estimated, so a later read can put the same
    /// hash above the mark. The estimate follows the wall clock, so the test
    /// moves the mark instead.
    #[test]
    fn a_mark_suppressed_undated_message_is_not_filed_once_above_the_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = retry_rig(tmp.path());
        std::fs::write(
            tmp.path().join("read-dump.json"),
            read_dump(RETRY_ROOM, &[("Hana Seo", "undated", "23:50", None)]),
        )
        .unwrap();
        let set_mark = |mark: &str| {
            let mut store = DedupeStore::load(tmp.path()).unwrap();
            store
                .high_water
                .insert(RETRY_ROOM.to_string(), mark.to_string());
            store.save(tmp.path()).unwrap();
        };

        set_mark("2999-01-01T00:00:00+09:00");
        let suppressed = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((suppressed.read, suppressed.new), (1, 0));

        set_mark("2000-01-01T00:00:00+09:00");
        let later = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((later.read, later.new), (1, 0));
    }

    // Transcript fixtures for window and gap tests.
    type Row = (String, String, String, Option<String>);

    fn row(body: &str, time: &str, date: Option<&str>) -> Row {
        (
            "Hana Seo".to_string(),
            body.to_string(),
            time.to_string(),
            date.map(str::to_string),
        )
    }

    /// `m{from}`..`m{to - 1}`, all at `time` on `date`.
    fn rows(from: usize, to: usize, time: &str, date: &str) -> Vec<Row> {
        (from..to)
            .map(|i| row(&format!("m{i}"), time, Some(date)))
            .collect()
    }

    /// `m{from}`..`m{to - 1}` on `date`, `m{i}` at `hour` plus `i` minutes:
    /// a filed tail that spans minutes, so the messages before the mark's
    /// minute are below it.
    fn timed(from: usize, to: usize, hour: usize, date: &str) -> Vec<Row> {
        (from..to)
            .map(|i| {
                let time = format!("{:02}:{:02}", hour + i / 60, i % 60);
                row(&format!("m{i}"), &time, Some(date))
            })
            .collect()
    }

    fn dump_of(rows: &[Row]) -> String {
        let refs: Vec<(&str, &str, &str, Option<&str>)> = rows
            .iter()
            .map(|(a, b, t, d)| (a.as_str(), b.as_str(), t.as_str(), d.as_deref()))
            .collect();
        read_dump(RETRY_ROOM, &refs)
    }

    fn show_rows(dir: &Path, rows: &[Row]) {
        std::fs::write(dir.join("read-dump.json"), dump_of(rows)).unwrap();
    }

    /// `retry_rig` at the default read window.
    fn window_rig(dir: &Path) -> (Config, KakaoClient) {
        let (mut config, client) = retry_rig(dir);
        config.read_limit = crate::config::DEFAULT_READ_LIMIT;
        (config, client)
    }

    /// Every envelope's `message.<field>` on the bus, sorted.
    fn filed(config: &Config, field: &str) -> Vec<String> {
        fn walk(dir: &Path, field: &str, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, field, out);
                } else if path.extension().is_some_and(|ext| ext == "json") {
                    let envelope: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                    out.push(envelope["message"][field].as_str().unwrap().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(&config.sync_root().join("messages"), field, &mut out);
        out.sort();
        out
    }

    /// Every envelope's text on the bus, sorted: a text twice is a message
    /// filed twice.
    fn filed_texts(config: &Config) -> Vec<String> {
        filed(config, "text")
    }

    fn assert_filed_once(config: &Config) {
        let texts = filed_texts(config);
        let mut unique = texts.clone();
        unique.dedup();
        assert_eq!(texts, unique, "a message was filed twice");
    }

    #[test]
    fn photo_burst_keeps_all_ten_texts_and_thirty_photos() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        let mut batch = timed(0, 40, 9, "2026-09-01");
        for item in &mut batch[1..] {
            item.3 = None;
        }
        for item in &mut batch[10..] {
            item.1 = "photo".into();
        }
        write_photo_dump(tmp.path(), &dump_of(&batch));
        let first = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((first.read, first.new), (40, 40));
        assert_eq!(
            filed_texts(&config).iter().filter(|s| s.is_empty()).count(),
            30
        );
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 0);

        let max = crate::config::MAX_READ_LIMIT as usize;
        let photos = vec![
            RawMessage {
                has_image: true,
                image_count: 1,
                ..Default::default()
            };
            max + 1
        ];
        assert_eq!(read_window(&photos, max).len(), max);
    }

    #[test]
    fn sliding_photo_window_retries_a_failed_text_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        let blocked = block_day(&config, "2026-08-31");
        for end in [28, 30, 31, 32, 33] {
            let mut batch = timed(0, end * 2, 9, "2026-09-01");
            batch[0].3 = Some("2026-08-31".into());
            for item in batch.iter_mut().skip(1).step_by(2) {
                item.1 = "photo".into();
            }
            write_photo_dump(tmp.path(), &dump_of(&batch));
            let cycle = retry_cycle(tmp.path(), &config, &client);
            let expected = match end {
                28 => 0,
                30 => 60,
                _ => 2,
            };
            assert_eq!(cycle.new, expected);
            if end == 28 {
                std::fs::remove_file(&blocked).unwrap();
            }
        }
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 0);
        let ids = filed(&config, "id");
        assert_eq!(ids.len(), 66);
        assert!(ids.windows(2).all(|pair| pair[0] != pair[1]));
        assert!(filed_texts(&config).contains(&"m0".to_string()));
    }

    /// Dated twins on both sides of the initial window boundary are
    /// numbered over the read. Photos must not change those text ids.
    #[test]
    fn dated_occurrences_include_twins_above_the_window() {
        let dump = |count: usize| {
            let mut rows = timed(0, count, 9, "2026-09-01");
            for index in [8, 10, 12] {
                rows[index] = row("t", "09:10", Some("2026-09-01"));
            }
            rows
        };
        let ids = |rows: &[Row]| -> Vec<String> {
            let parsed = crate::native::parse_dump(&photo_dump(&dump_of(rows))).unwrap();
            let read = crate::native::extract_messages(&parsed, 101).messages;
            let counts = occurrence_counts(&read);
            read.iter()
                .zip(counts)
                .filter(|(raw, _)| !raw.is_photo_only())
                .skip(rows.iter().filter(|r| r.1 != "photo").count() - 30)
                .map(|(raw, n)| {
                    kakao::build_envelope(
                        RETRY_ROOM,
                        "x",
                        raw,
                        &state::now_local(),
                        n,
                        kakao::ENGINE_NATIVE,
                    )
                    .message
                    .id
                })
                .collect()
        };
        for count in [40, 45] {
            let rows = dump(count);
            let capped = ids(&rows);
            assert_eq!(capped.len(), 30);
            let mut mixed = rows.clone();
            for index in (0..count).rev().step_by(3) {
                mixed.insert(index, row("photo", &rows[index].2, None));
            }
            assert_eq!(ids(&mixed), capped);
            let tmp = tempfile::tempdir().unwrap();
            let (config, client) = window_rig(tmp.path());
            write_photo_dump(tmp.path(), &dump_of(&mixed));
            let room = retry_cycle(tmp.path(), &config, &client);
            let on_bus = filed(&config, "id");
            assert!(room.new > capped.len());
            assert!(capped.iter().all(|id| on_bus.contains(id)));
        }

        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        let mut expected = std::collections::BTreeSet::new();
        for count in [40, 45] {
            show_rows(tmp.path(), &dump(count));
            let room = retry_cycle(tmp.path(), &config, &client);
            let capped = ids(&dump(count));
            let before = expected.len();
            expected.extend(capped);
            assert_eq!(room.new, expected.len() - before, "{count} messages");
            let on_bus: std::collections::BTreeSet<String> =
                filed(&config, "id").into_iter().collect();
            assert_eq!(on_bus, expected, "{count} messages");
        }
    }

    #[test]
    fn without_a_mark_or_with_a_captured_message_the_read_is_not_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        show_rows(tmp.path(), &timed(0, 40, 9, "2026-09-01"));

        let first = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((first.read, first.new, first.truncated), (40, 30, false));

        let mut more = timed(0, 40, 9, "2026-09-01");
        more.extend(timed(40, 45, 9, "2026-09-02"));
        show_rows(tmp.path(), &more);
        let second = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((second.read, second.new, second.truncated), (45, 5, false));
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.ring_len(RETRY_ROOM), 70);
        assert_eq!(store.high_water[RETRY_ROOM], "2026-09-02T09:44:00+09:00");
        // m0..m9 were never in a window.
        assert_eq!(filed_texts(&config).len(), 35);
        assert!(!filed_texts(&config).contains(&"m0".to_string()));
    }

    #[test]
    fn the_first_row_must_be_dated_and_written_to_report_a_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client) = window_rig(dir);
        show_rows(dir, &rows(0, 1, "09:00", "2026-09-01"));
        assert_eq!(retry_cycle(dir, &config, &client).new, 1);
        show_rows(dir, &rows(1, 2, "09:00", "2026-09-02"));
        let blocked = block_day(&config, "2026-09-02");
        let failed = retry_cycle(dir, &config, &client);
        assert_eq!((failed.new, failed.truncated), (0, false));
        std::fs::remove_file(blocked).unwrap();
        let retry = retry_cycle(dir, &config, &client);
        assert_eq!((retry.new, retry.truncated), (1, true));
        show_rows(dir, &[row("0", "10:00", None)]);
        assert!(!retry_cycle(dir, &config, &client).truncated);
    }

    /// After a gap, file the full loaded read and flag possible earlier loss.
    #[test]
    fn a_read_with_nothing_captured_is_truncated_and_the_next_cycle_clears_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        show_rows(tmp.path(), &rows(0, 1, "09:00", "2026-09-01"));
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 1);

        // m0 has scrolled out of the dump.
        show_rows(tmp.path(), &timed(1, 46, 9, "2026-09-02"));
        let truncated = retry_cycle(tmp.path(), &config, &client);
        assert_eq!(
            (truncated.read, truncated.new, truncated.truncated),
            (45, 45, true)
        );
        let log = std::fs::read_to_string(tmp.path().join("relay.log")).unwrap();
        assert!(
            log.contains("read truncated in 1 of 1 rooms (older messages may be missing): ["),
            "{log}"
        );

        show_rows(tmp.path(), &timed(1, 47, 9, "2026-09-02"));
        let next = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((next.read, next.new, next.truncated), (46, 1, false));
        let texts = filed_texts(&config);
        assert_eq!(texts.len(), 47);
        assert!(texts.contains(&"m15".to_string()));
        assert_filed_once(&config);
    }

    /// Truncation does not hold back the last-read date. A
    /// later open loads the same rows and recovers nothing, so a truncated
    /// read whose envelopes were all written (files off) is dated; the room
    /// is reported `truncated` instead.
    #[test]
    fn a_truncated_read_with_everything_else_complete_is_dated() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        show_rows(tmp.path(), &rows(0, 1, "09:00", "2026-09-01"));
        retry_cycle(tmp.path(), &config, &client);
        std::fs::remove_file(state::LastRead::path(tmp.path())).unwrap();

        show_rows(tmp.path(), &rows(1, 46, "09:00", "2026-09-02"));
        let room = retry_cycle(tmp.path(), &config, &client);
        assert_eq!((room.new, room.truncated), (45, true));
        let slug = &build_slug_map(&config, &config.sync_root()).unwrap()[RETRY_ROOM];
        assert_eq!(
            state::LastRead::load(tmp.path()).date_of(slug, RETRY_ROOM),
            Some(read_date(config.now().date()))
        );
    }

    /// The second twin is inside the short window, the first one above it.
    /// Both have the same legacy key but distinct dated occurrence numbers.
    #[test]
    fn a_window_in_the_mark_minute_is_not_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        let first_read = vec![
            row("p", "08:59", Some("2026-09-01")),
            row("x", "09:00", Some("2026-09-01")),
        ];
        show_rows(tmp.path(), &first_read);
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 2);

        let mut dump = first_read;
        dump.extend(rows(0, 5, "09:00", "2026-09-01"));
        dump.push(row("x", "09:00", Some("2026-09-01")));
        dump.extend(rows(5, 34, "09:00", "2026-09-01"));
        show_rows(tmp.path(), &dump);
        for cycle in 0..3 {
            let room = retry_cycle(tmp.path(), &config, &client);
            let new = if cycle == 0 { 35 } else { 0 };
            assert_eq!(
                (room.read, room.new, room.truncated),
                (37, new, false),
                "cycle {cycle}"
            );
        }
        let texts = filed_texts(&config);
        assert_eq!(texts.len(), 37);
        assert!(texts.contains(&"m0".to_string()));
        assert_eq!(texts.iter().filter(|text| *text == "x").count(), 2);
        let mut ids = filed(&config, "id");
        ids.dedup();
        assert_eq!(ids.len(), texts.len());
    }

    #[test]
    fn full_read_after_a_gap_is_filed_once_even_with_photos_at_the_cap() {
        for limit in [80, 100] {
            let tmp = tempfile::tempdir().unwrap();
            let (mut config, client) = window_rig(tmp.path());
            config.read_limit = limit;
            show_rows(tmp.path(), &rows(0, 1, "09:00", "2026-09-01"));
            assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 1);
            let mut batch = timed(1, 102, 9, "2026-09-02");
            if limit == 80 {
                for item in batch.iter_mut().step_by(3) {
                    item.1 = "photo".into();
                }
            }
            write_photo_dump(tmp.path(), &dump_of(&batch));
            let room = retry_cycle(tmp.path(), &config, &client);
            assert_eq!((room.read, room.new, room.truncated), (101, 101, true));
            let again = retry_cycle(tmp.path(), &config, &client);
            assert_eq!((again.new, again.truncated), (0, false));
            assert_eq!(filed(&config, "id").len(), 102);
        }
    }

    /// A short room, every message in the mark's minute: the window holds
    /// the whole read, so nothing was cut; it is not truncated, and only the
    /// arrivals are filed.
    #[test]
    fn a_short_room_in_the_mark_minute_is_not_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, client) = window_rig(tmp.path());
        show_rows(tmp.path(), &rows(0, 3, "09:00", "2026-09-01"));
        assert_eq!(retry_cycle(tmp.path(), &config, &client).new, 3);

        show_rows(tmp.path(), &rows(0, 5, "09:00", "2026-09-01"));
        for (cycle, new) in [2, 0, 0].into_iter().enumerate() {
            let room = retry_cycle(tmp.path(), &config, &client);
            assert_eq!(
                (room.read, room.new, room.truncated),
                (5, new, false),
                "cycle {cycle}"
            );
        }
        assert_eq!(filed_texts(&config).len(), 5);
        assert_filed_once(&config);
    }

    #[test]
    fn select_rooms_keeps_priority_order_dedupes_and_rejects_unmanaged() {
        let chat = |name: &str, enabled: bool, priority: crate::config::Priority| {
            crate::config::ChatConfig {
                name: name.to_string(),
                enabled,
                priority,
                ..Default::default()
            }
        };
        let config = Config {
            chats: vec![
                chat("c", true, crate::config::Priority::Low),
                chat("a", true, crate::config::Priority::High),
                chat("b", false, crate::config::Priority::High),
                chat("d", true, crate::config::Priority::Medium),
            ],
            ..Config::default()
        };
        let names = |rooms: Vec<&ChatConfig>| {
            rooms
                .iter()
                .map(|chat| chat.name.clone())
                .collect::<Vec<_>>()
        };

        // No selection: every managed room, in poll order.
        assert_eq!(names(select_rooms(&config, &[]).unwrap()), ["a", "d", "c"]);
        // A selection keeps poll order and drops the duplicate.
        assert_eq!(
            names(
                select_rooms(
                    &config,
                    &["c".to_string(), "a".to_string(), "c".to_string()]
                )
                .unwrap()
            ),
            ["a", "c"]
        );
        // Disabled and unknown rooms are refused, named in the message.
        assert!(select_rooms(&config, &["b".to_string()])
            .unwrap_err()
            .contains("\"b\""));
        assert!(select_rooms(&config, &["zzz".to_string()])
            .unwrap_err()
            .contains("\"zzz\""));
    }

    #[test]
    fn windows_to_close_covers_the_room_and_the_room_the_read_actually_opened() {
        assert!(windows_to_close(false, "방", None).is_empty());
        assert_eq!(windows_to_close(true, "방", None), vec!["방".to_string()]);
        // A mismatch leaves the other room's window open, not this one's, but
        // both are closed because either may be the one that stayed.
        assert_eq!(
            windows_to_close(true, "방", Some("다른 방")),
            vec!["방".to_string(), "다른 방".to_string()]
        );
        // No duplicate close when the read resolved to the room asked for.
        assert_eq!(
            windows_to_close(true, "방", Some("방")),
            vec!["방".to_string()]
        );
    }

    #[test]
    fn same_message_records_once() {
        let mut store = DedupeStore::default();
        assert!(store.record("room", "hash1"));
        assert!(!store.record("room", "hash1"));
        assert!(store.seen("room", "hash1"));
        assert_eq!(store.ring_len("room"), 1);
    }

    #[test]
    fn ring_evicts_oldest_at_capacity() {
        let mut store = DedupeStore::default();
        for i in 0..RING_CAPACITY + 5 {
            store.record("room", &format!("hash{i}"));
        }
        assert_eq!(store.ring_len("room"), RING_CAPACITY);
        assert!(!store.seen("room", "hash0"));
        assert!(store.seen("room", &format!("hash{}", RING_CAPACITY + 4)));
    }

    #[test]
    fn rings_are_per_room() {
        let mut store = DedupeStore::default();
        store.record("a", "same-hash");
        assert!(store.record("b", "same-hash"));
    }

    #[test]
    fn save_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = DedupeStore::default();
        store.record("가람모임", "h1");
        store.record("가람모임", "h2");
        store.save(tmp.path()).unwrap();

        let loaded = DedupeStore::load(tmp.path()).unwrap();
        assert!(loaded.seen("가람모임", "h1"));
        assert!(loaded.seen("가람모임", "h2"));
        assert!(!loaded.seen("가람모임", "h3"));
    }

    #[test]
    fn occurrence_counts_numbers_repeats_within_a_read() {
        let unique = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let repeat = RawMessage {
            author: "Bob".to_string(),
            body: "same text".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let messages = vec![unique.clone(), repeat.clone(), repeat];
        assert_eq!(occurrence_counts(&messages), vec![1, 1, 2]);
    }

    #[test]
    fn occurrence_counts_normalizes_before_keying() {
        // "hello" vs "hello " differ only by trailing whitespace, which the
        // hash input normalization strips before hashing. Keying on raw
        // text would give both occurrence 1 and then collide on one hash.
        let padded = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let unpadded = RawMessage {
            author: "Alice".to_string(),
            body: "hello ".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let messages = vec![padded.clone(), unpadded.clone()];
        let occurrences = occurrence_counts(&messages);
        assert_eq!(occurrences, vec![1, 2]);

        let reference = state::parse_rfc3339("2026-09-02T00:00:00+09:00")
            .unwrap()
            .to_zoned_datetime(state::kst());
        let env1 = kakao::build_envelope(
            "room",
            "slug",
            &padded,
            &reference,
            occurrences[0],
            kakao::ENGINE_NATIVE,
        );
        let env2 = kakao::build_envelope(
            "room",
            "slug",
            &unpadded,
            &reference,
            occurrences[1],
            kakao::ENGINE_NATIVE,
        );
        assert_ne!(env1.message.id, env2.message.id);
    }

    #[test]
    fn dedupe_refuses_a_dangling_link_or_failed_backup() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("dedupe.json");
        std::os::unix::fs::symlink(dir.join("missing"), &path).unwrap();
        assert!(DedupeStore::load(dir).unwrap_err().contains("dedupe.json"));
        assert!(path.is_symlink());
        std::fs::remove_file(&path).unwrap();

        let damaged = [255, 254, 253];
        std::fs::write(&path, damaged).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = DedupeStore::load(dir);
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = failed.unwrap_err();
        assert!(error.contains("cannot preserve corrupt dedupe.json"));
        assert!(error.contains("write access") && error.contains("free space"));
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn corrupt_dedupe_file_starts_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("dedupe.json"), "not json").unwrap();
        let store = DedupeStore::load(tmp.path()).unwrap();
        assert_eq!(store.ring_len("anything"), 0);
    }

    #[test]
    fn high_water_suppresses_older_unseen_hash() {
        let mut store = DedupeStore::default();
        store.observe_high_water("room", "2026-09-02T10:00:00+09:00");
        // Below the mark: already collected territory, ring or not.
        assert!(store.below_high_water("room", "2026-09-01T23:59:00+09:00"));
        // At the mark: same Kakao minute can still hold a genuinely new
        // message, so it is not suppressed.
        assert!(!store.below_high_water("room", "2026-09-02T10:00:00+09:00"));
        // Above the mark: news.
        assert!(!store.below_high_water("room", "2026-09-02T10:01:00+09:00"));
        // Unknown room has no mark.
        assert!(!store.below_high_water("other", "2026-01-01T00:00:00+09:00"));
    }

    #[test]
    fn high_water_equal_sent_at_is_not_suppressed() {
        let mut store = DedupeStore::default();
        store.observe_high_water("room", "2026-09-02T10:00:00+09:00");
        // A new message sharing the mark's minute must not be suppressed...
        assert!(!store.below_high_water("room", "2026-09-02T10:00:00+09:00"));
        // ...while a strictly older one still is.
        assert!(store.below_high_water("room", "2026-09-02T09:59:00+09:00"));
    }

    #[test]
    fn high_water_only_moves_forward() {
        let mut store = DedupeStore::default();
        store.observe_high_water("room", "2026-09-02T10:00:00+09:00");
        store.observe_high_water("room", "2026-09-01T09:00:00+09:00");
        assert!(store.below_high_water("room", "2026-09-02T09:59:00+09:00"));
        store.observe_high_water("room", "2026-09-03T08:00:00+09:00");
        assert!(store.below_high_water("room", "2026-09-02T23:59:00+09:00"));
    }

    #[test]
    fn high_water_survives_save_load_and_old_files_load() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = DedupeStore::default();
        store.record("room", "h1");
        store.observe_high_water("room", "2026-09-02T10:00:00+09:00");
        store.save(tmp.path()).unwrap();

        let loaded = DedupeStore::load(tmp.path()).unwrap();
        assert!(loaded.seen("room", "h1"));
        assert!(loaded.below_high_water("room", "2026-09-02T09:00:00+09:00"));

        // Files written before the field existed (no high_water key) load fine.
        std::fs::write(
            tmp.path().join("dedupe.json"),
            r#"{"rings":{"room":["h2"]}}"#,
        )
        .unwrap();
        let legacy = DedupeStore::load(tmp.path()).unwrap();
        assert!(legacy.seen("room", "h2"));
        assert!(!legacy.below_high_water("room", "2026-09-02T09:00:00+09:00"));
    }

    #[test]
    fn obsolete_retry_entries_are_logged_and_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedupe.json");
        std::fs::write(&path, r#"{"rings":{"0":["h"]},"retry":{"0":["f"]}}"#).unwrap();
        let store = DedupeStore::load(dir.path()).unwrap();
        assert!(store.seen("0", "h"));
        assert_eq!(log_count(dir.path(), "dropped 1 legacy retry"), 1);
        store.save(dir.path()).unwrap();
        assert!(!std::fs::read_to_string(path).unwrap().contains("retry"));
    }

    #[test]
    fn scheduler_wiring_covers_daily_catchup_legacy_and_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let date = jiff::civil::Date::new(2026, 8, 23).unwrap();
        let before = date.at(2, 0, 0, 0).to_zoned_datetime(state::kst()).unwrap();
        let after = date.at(4, 0, 0, 0).to_zoned_datetime(state::kst()).unwrap();
        let daily = Config {
            timezone: Some(jiff::tz::TimeZone::get("Asia/Seoul").unwrap()),
            schedule: Some(crate::config::ScheduleConfig::default()),
            ..Config::default()
        };
        assert!(!collection_due(&daily, tmp.path(), &before, None));
        assert!(collection_due(&daily, tmp.path(), &after, None));
        state::set_paused(tmp.path(), true).unwrap();
        assert!(!collection_due(&daily, tmp.path(), &after, None));
        state::set_paused(tmp.path(), false).unwrap();
        assert!(state::claim_daily_run(tmp.path(), date).unwrap());
        assert!(!collection_due(&daily, tmp.path(), &after, None));

        let legacy = Config {
            poll_interval_seconds: 300,
            ..Config::default()
        };
        assert!(collection_due(
            &legacy,
            tmp.path(),
            &after,
            Some(std::time::Duration::from_secs(300))
        ));
        assert!(!collection_due(
            &legacy,
            tmp.path(),
            &after,
            Some(std::time::Duration::from_secs(299))
        ));
    }

    #[test]
    fn heartbeat_writes_immediately_and_keeps_legacy_deadline_stable() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.yaml");
        let sync_root = tmp.path().join("bus");
        let config = Config {
            sync_root: sync_root.display().to_string(),
            ..Config::default()
        };
        config.save(&config_path).unwrap();
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        heartbeat_once(&config_path, tmp.path().join("state").as_path(), &runtime);
        let first = runtime.read().unwrap().next_poll_at.clone();
        assert!(sync_root.join("status/relay.json").exists());
        assert!(first.is_none());
        {
            let mut rt = runtime.write().unwrap();
            rt.next_poll_at = Some("2026-08-23T12:05:00+09:00".to_string());
        }
        heartbeat_once(&config_path, tmp.path().join("state").as_path(), &runtime);
        assert_eq!(
            runtime.read().unwrap().next_poll_at.as_deref(),
            Some("2026-08-23T12:05:00+09:00")
        );
    }

    #[test]
    fn paused_daily_runtime_still_reports_due_truth() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            schedule: Some(crate::config::ScheduleConfig {
                time: "00:00".to_string(),
            }),
            ..Config::default()
        };
        state::set_paused(tmp.path(), true).unwrap();
        let mut runtime = RuntimeInfo::default();
        refresh_schedule_runtime(&config, tmp.path(), &mut runtime);
        assert!(runtime.schedule_due);
        assert_eq!(runtime.schedule_mode.as_deref(), Some("daily"));
    }

    #[test]
    fn daily_retry_backoff_blocks_one_second_error_loop() {
        let now = std::time::Instant::now();
        let retry_at = now + BLOCK_RETRY_MIN;
        assert!(!retry_ready(now, Some(retry_at)));
        assert!(retry_ready(retry_at, Some(retry_at)));
        assert!(retry_ready(now, None));
    }

    #[test]
    fn interrupted_pause_unclaims_only_before_all_enabled_rooms() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _, _) = native_rig(dir, &[BUDDY, PAL]);
        let mut report = CycleReport {
            rooms: vec![RoomCycleCount::default()],
            ..Default::default()
        };
        // A pause requested after a cycle ended cannot turn it into an interruption.
        state::set_paused(dir, true).unwrap();
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));
        report.paused = true;
        assert!(should_unclaim_interrupted_daily(&config, &report, dir));
        state::set_paused(dir, false).unwrap();
        assert!(should_unclaim_interrupted_daily(&config, &report, dir));
        // A safely skipped room was already decided, even after resume.
        report.skipped_unchanged = 1;
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));
        report.skipped_unchanged = 0;
        report.rooms.push(RoomCycleCount::default());
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));
        report.collection_blocked = true;
        assert!(!should_unclaim_interrupted_daily(&config, &report, dir));
        report.rooms.clear();
        assert!(!should_unclaim_interrupted_daily(
            &Config::default(),
            &report,
            dir
        ));
    }

    #[test]
    fn daily_claim_failure_backs_off_and_logs_once_without_stopping_sends() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let invalid = dir.join("not-a-directory");
        std::fs::write(&invalid, b"").unwrap();
        let date = state::now_local().date();
        let config = Config {
            send: crate::config::SendConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut runtime = RuntimeInfo::default();
        let mut backoff = BlockBackoff::default();
        for seconds in [60, 120, 240, 480, 900, 900] {
            begin_cycle(&mut runtime, "scheduled");
            let err = state::claim_daily_run(&invalid, date).unwrap_err();
            let delay = daily_claim_failed(dir, &mut runtime, &err, &mut backoff);
            assert_eq!(delay, Some(Duration::from_secs(seconds)));
            assert!(!runtime.cycle_in_progress);
            assert!(runtime.last_cycle_finished.is_some());
            assert!(send_queue_due(&config, &runtime, false, false, None));
        }
        assert_eq!(runtime.errors.len(), 1);
        assert_eq!(log_count(dir, "cannot claim daily run"), 1);
        assert!(state::claim_daily_run(dir, date).unwrap());
        assert!(!state::claim_daily_run(dir, date).unwrap());
        assert_eq!(
            after_scheduled_cycle(&CycleReport::default(), &mut backoff),
            None
        );
        assert_eq!(backoff.next_delay(), BLOCK_RETRY_MIN);
    }

    #[test]
    fn daily_refresh_preserves_a_concurrent_manual_request() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            schedule: Some(crate::config::ScheduleConfig::default()),
            sync_root: dir.join("bus").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
        std::thread::scope(|scope| {
            let (started, during) = std::sync::mpsc::sync_channel(0);
            let (resume, wait) = std::sync::mpsc::sync_channel(0);
            let shared = runtime.clone();
            scope.spawn(move || {
                DURING_SCHEDULE_REFRESH.set(Some(Box::new(move || {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                })));
                refresh_runtime_now(&config, dir, &shared);
            });
            // Force the request into the old read/replace gap. With one write
            // lock it waits its turn instead. Neither outcome depends on sleeps.
            during.recv().unwrap();
            let attempt = runtime.try_write();
            resume.send(()).unwrap();
            let mut rt = attempt.unwrap_or_else(|_| runtime.write().unwrap());
            assert!(rt.queue_manual("request".into(), vec![BUDDY.into()]));
        });
        let mut rt = runtime.write().unwrap();
        assert_eq!(rt.schedule_mode.as_deref(), Some("daily"));
        assert_eq!(
            rt.manual_active.as_ref().map(|op| op.id.as_str()),
            Some("request")
        );
        assert_eq!(take_pending_manual(&mut rt).unwrap(), [BUDDY]);
        assert!(take_pending_manual(&mut rt).is_none());
    }

    // -----------------------------------------------------------------
    // The cycle-start chats pass

    const GARDEN: &str = "Garden Club";
    const CHESS: &str = "Chess Circle";

    /// A managed title the chats pass finds on two rows is skipped, never
    /// read, and counted in `rooms_failing`; the other room is read as usual.
    #[test]
    fn an_ambiguous_room_is_skipped_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[GARDEN, CHESS]);
        set_chats(
            &driver,
            &[(GARDEN, "12"), (CHESS, "Sep 15"), (GARDEN, "Sep 14")],
        );
        // The native read of the skipped room would fail anyway: the skip,
        // not the failure, decides.
        set_open_reply(
            &driver,
            GARDEN,
            Some(r#"{"error":"[WINDOW_NOT_READY] chat window did not open"}"#),
        );

        let report = native_cycle(dir, &config, &client, &[]);
        let garden = report
            .rooms
            .iter()
            .find(|room| room.chat == GARDEN)
            .unwrap();
        assert!(
            garden
                .error
                .as_deref()
                .is_some_and(|error| error.contains("ambiguous")),
            "{garden:?}"
        );
        let chess = report.rooms.iter().find(|room| room.chat == CHESS).unwrap();
        assert!(chess.error.is_none(), "{chess:?}");
        assert!(
            !driver_args(&driver)
                .iter()
                .any(|line| line.contains(GARDEN)),
            "the driver touched the skipped room"
        );
        assert_eq!(
            heartbeat_failing(&config, dir),
            serde_json::json!([{"slug": garden.slug, "count": 1}])
        );
        let blocker = RoomsFailing::load(dir).rooms[&garden.slug].blocker.clone();
        assert_eq!(
            blocker.map(|blocker| blocker.cause),
            Some(kakao::BlockerCause::SharedTitleAtCycleStart)
        );
        assert_eq!(
            log_count(
                dir,
                "skipped Garden Club: several chat rooms share this title"
            ),
            1
        );
        assert_eq!(driver_args(&driver)[1], "chats --limit 500");
    }

    /// When the chats pass fails, the marks in the last published rooms.json
    /// decide, and the cycle says so.
    #[test]
    fn the_published_marks_stand_in_when_the_chats_pass_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &[GARDEN, CHESS]);
        std::fs::write(
            format!("{}.chats", driver.display()),
            r#"{"error":"[WINDOW_NOT_READY] no chat-list table in the main window"}"#,
        )
        .unwrap();
        let entry = |name: &str, ambiguous: bool| crate::rooms::RoomEntry {
            name: name.to_string(),
            chat_id: None,
            last_message: None,
            slug: crate::rooms::slugify_base(name),
            managed: true,
            send_allowed: false,
            priority: "medium".to_string(),
            last_activity: None,
            scan_row: Some(0),
            ambiguous,
            kind: None,
            candidate_kinds: Vec::new(),
        };
        let file = crate::rooms::rooms_file(vec![entry(GARDEN, true), entry(CHESS, false)], 0, 1);
        crate::rooms::write_rooms_file(&config.sync_root(), &file).unwrap();

        let report = native_cycle(dir, &config, &client, &[]);
        let garden = report
            .rooms
            .iter()
            .find(|room| room.chat == GARDEN)
            .unwrap();
        assert!(garden.error.as_deref().unwrap().contains("ambiguous"));
        assert!(report
            .rooms
            .iter()
            .any(|room| room.chat == CHESS && room.error.is_none()));
        assert_eq!(
            log_count(
                dir,
                "using the ambiguity marks in the last published rooms.json (1 marked)"
            ),
            1
        );
        assert!(!driver_args(&driver)
            .iter()
            .any(|line| line.contains(GARDEN)));
    }

    /// A configured kind that picks out one of the same-titled rows keeps
    /// the room in the cycle, opened with that kind.
    #[test]
    fn a_kind_pinned_title_is_not_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &[GARDEN]);
        config.chats[0].kind = Some(crate::config::RoomKind::Direct);
        set_chats(&driver, &[(GARDEN, "12"), (GARDEN, "Sep 14")]);

        let report = native_cycle(dir, &config, &client, &[]);
        assert!(report.rooms[0].error.is_none(), "{:?}", report.rooms[0]);
        assert!(driver_args(&driver).contains(&"open Garden Club --kind direct".to_string()));
        assert_eq!(log_count(dir, "skipped"), 0);
        // Nothing managed was marked: one pass is enough.
        assert_eq!(chats_passes(&driver), 1);
    }

    fn chats_passes(driver: &Path) -> usize {
        driver_args(driver)
            .iter()
            .filter(|line| line.starts_with("chats"))
            .count()
    }

    /// A row read twice while it moved looks like a
    /// twin; a mark the second pass does not repeat is dropped, one both
    /// passes make stands, and a failed second pass keeps the first's.
    #[test]
    fn a_mark_stands_only_when_a_second_pass_repeats_it() {
        let twins = [(GARDEN, "12"), (CHESS, "Sep 15"), (GARDEN, "Sep 14")];
        let single = [(GARDEN, "12"), (CHESS, "Sep 15")];
        let error = r#"{"error":"[WINDOW_NOT_READY] no chat-list table in the main window"}"#;
        for (second, skipped) in [
            (Some(&single[..]), false),
            (Some(&twins[..]), true),
            (None, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &[GARDEN, CHESS]);
            set_chats_reply(&driver, "chats.1", &twins);
            match second {
                Some(rows) => set_chats_reply(&driver, "chats.2", rows),
                None => std::fs::write(format!("{}.chats.2", driver.display()), error).unwrap(),
            }

            let report = native_cycle(dir, &config, &client, &[]);
            let garden = report
                .rooms
                .iter()
                .find(|room| room.chat == GARDEN)
                .unwrap();
            assert_eq!(
                garden
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("ambiguous")),
                skipped,
                "{second:?}: {garden:?}"
            );
            assert_eq!(chats_passes(&driver), 2, "{second:?}");
            assert_eq!(
                driver_args(&driver)
                    .iter()
                    .any(|line| line.contains(GARDEN)),
                !skipped,
                "{second:?}"
            );
            let expected_log = match second {
                Some(rows) if rows.len() == 2 => "not confirmed by a second pass",
                Some(_) => "skipped Garden Club",
                None => "keeping the first pass's marks",
            };
            assert_eq!(log_count(dir, expected_log), 1, "{second:?}");
        }
    }

    // -----------------------------------------------------------------
    // The skip-unchanged decision, shadow measurement and opt-in gate

    use crate::config::RoomKind;

    fn day(month: i8, date: i8) -> jiff::civil::Date {
        jiff::civil::Date::new(2026, month, date).unwrap()
    }

    /// 2026-11-23 is a Monday, 2026-11-22 the full-sweep Sunday.
    const MONDAY: (i8, i8) = (11, 23);

    #[test]
    fn the_skip_decision_table() {
        let monday = day(MONDAY.0, MONDAY.1);
        let sunday = day(11, 22);
        let read = Some(day(11, 22));
        // (row date, last read, files pending, failing, scheduled, today) -> skip
        let cases = [
            (
                "earlier",
                Some(day(11, 19)),
                read,
                false,
                false,
                true,
                monday,
                true,
            ),
            (
                "equal date",
                Some(day(11, 22)),
                read,
                false,
                false,
                true,
                monday,
                false,
            ),
            (
                "time label (today)",
                Some(monday),
                read,
                false,
                false,
                true,
                monday,
                false,
            ),
            (
                "never read",
                Some(day(11, 19)),
                None,
                false,
                false,
                true,
                monday,
                false,
            ),
            (
                "unparsed or no row",
                None,
                read,
                false,
                false,
                true,
                monday,
                false,
            ),
            (
                "file pending",
                Some(day(11, 19)),
                read,
                true,
                false,
                true,
                monday,
                false,
            ),
            (
                "failing room",
                Some(day(11, 19)),
                read,
                false,
                true,
                true,
                monday,
                false,
            ),
            (
                "manual cycle",
                Some(day(11, 19)),
                read,
                false,
                false,
                false,
                monday,
                false,
            ),
            (
                "sweep day",
                Some(day(11, 19)),
                read,
                false,
                false,
                true,
                sunday,
                false,
            ),
        ];
        for (name, row, last, pending, failing, scheduled, today, skip) in cases {
            assert_eq!(
                would_skip(row, last, pending, failing, scheduled, today),
                skip,
                "{name}"
            );
        }
    }

    fn scan_row(
        title: &str,
        kind: RoomKind,
        date: Option<jiff::civil::Date>,
    ) -> crate::rooms::ScanRow {
        crate::rooms::ScanRow {
            title: title.to_string(),
            chat_id: String::new(),
            last_message: None,
            last_activity: date,
            row: 0,
            kind: Some(kind),
        }
    }

    /// The room's row is the one row with its title (and kind, when set);
    /// a marked title, several rows, no row or an unparsed label give none.
    #[test]
    fn the_row_date_needs_exactly_one_unmarked_row() {
        let scan = crate::rooms::JoinedScan {
            rooms: vec![
                scan_row("Garden Club", RoomKind::Group, Some(day(11, 19))),
                scan_row("Twin Room", RoomKind::Group, Some(day(11, 18))),
                scan_row("Twin Room", RoomKind::Direct, Some(day(11, 17))),
                scan_row("No Label", RoomKind::Direct, None),
            ],
            unnamed_rows: 0,
            passes: 1,
        };
        let chat = |name: &str, kind: Option<RoomKind>| ChatConfig {
            name: name.to_string(),
            kind,
            ..Default::default()
        };
        let none = std::collections::HashSet::new();
        assert_eq!(
            row_date(&scan, &none, &chat("Garden Club", None)),
            Some(day(11, 19))
        );
        let marked: std::collections::HashSet<String> = ["Garden Club".to_string()].into();
        assert_eq!(row_date(&scan, &marked, &chat("Garden Club", None)), None);
        assert_eq!(row_date(&scan, &none, &chat("Twin Room", None)), None);
        assert_eq!(
            row_date(&scan, &none, &chat("Twin Room", Some(RoomKind::Direct))),
            Some(day(11, 17))
        );
        assert_eq!(
            row_date(&scan, &none, &chat("Garden Club", Some(RoomKind::Direct))),
            None
        );
        assert_eq!(row_date(&scan, &none, &chat("No Label", None)), None);
        assert_eq!(row_date(&scan, &none, &chat("Beyond The Scan", None)), None);
    }

    /// A chat-list row as real dumps carry it (cell, profile button, title,
    /// a group's member count, the date label, scroll area, preview, an
    /// unread count); titles and text invented.
    fn chat_list_row(
        index: usize,
        title: &str,
        members: Option<&str>,
        label: Option<&str>,
        unread: Option<&str>,
    ) -> serde_json::Value {
        let mut items = vec![
            serde_json::json!({"role": "AXCell"}),
            serde_json::json!({"role": "AXButton", "description": "Profile"}),
            serde_json::json!({"role": "AXStaticText", "value": title}),
        ];
        items.extend(
            members.map(|value| serde_json::json!({"role": "AXStaticText", "value": value})),
        );
        items
            .extend(label.map(|value| serde_json::json!({"role": "AXStaticText", "value": value})));
        items.push(serde_json::json!({"role": "AXScrollArea"}));
        items.push(serde_json::json!({"role": "AXTextArea", "value": "See you at the meeting."}));
        items.extend(
            unread.map(|value| serde_json::json!({"role": "AXStaticText", "value": value})),
        );
        serde_json::json!({"index": index, "items": items})
    }

    /// The labels a chat-list pass carries, judged by the
    /// extractor's own helpers, then the rule against a read last night.
    #[test]
    fn chat_list_labels_feed_the_decision() {
        let monday = day(MONDAY.0, MONDAY.1);
        let dump = serde_json::json!({"rows": [
            chat_list_row(0, "Garden Club", Some("12"), Some("1:26\u{202f}PM"), Some("3")),
            chat_list_row(1, "Hana Seo", None, Some("Yesterday"), Some("5")),
            chat_list_row(2, "Book Circle", Some("8"), Some("Nov 19"), None),
            chat_list_row(3, "Old Friends", None, Some("3/26/25"), Some("1")),
            chat_list_row(4, "Unlabelled", None, None, None),
        ]})
        .to_string();
        let scan =
            crate::native::extract_chats(&crate::native::parse_chats_dump(&dump).unwrap(), monday)
                .unwrap();
        let dates: Vec<Option<jiff::civil::Date>> =
            scan.rooms.iter().map(|row| row.last_activity).collect();
        assert_eq!(
            dates,
            [
                Some(monday),
                Some(day(11, 22)),
                Some(day(11, 19)),
                jiff::civil::Date::new(2025, 3, 26).ok(),
                None
            ]
        );
        let none = std::collections::HashSet::new();
        let skips: Vec<bool> = scan
            .rooms
            .iter()
            .map(|row| {
                let chat = ChatConfig {
                    name: row.title.clone(),
                    ..Default::default()
                };
                would_skip(
                    row_date(&scan, &none, &chat),
                    Some(day(11, 22)),
                    false,
                    false,
                    true,
                    monday,
                )
            })
            .collect();
        assert_eq!(skips, [false, false, true, true, false]);
    }

    fn shadow_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        kind: &'static str,
    ) -> CycleReport {
        shadow_cycle_on(dir, config, client, kind, day(MONDAY.0, MONDAY.1))
    }

    fn shadow_cycle_on(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        kind: &'static str,
        date: jiff::civil::Date,
    ) -> CycleReport {
        TEST_TODAY.with(|today| today.set(Some(date)));
        let mut runtime = RuntimeInfo {
            cycle_kind: Some(kind),
            ..Default::default()
        };
        poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        )
    }

    fn opens_and_reads(driver: &Path) -> Vec<String> {
        driver_args(driver)
            .into_iter()
            .filter(|line| line.starts_with("open ") || line.starts_with("read "))
            .collect()
    }

    #[test]
    fn skip_unchanged_earns_seven_reads_preserves_state_and_collects_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &["Quiet"]);
        config.schedule = Some(Default::default());
        config.collect.skip_unchanged = true;
        set_chats(&driver, &[("Quiet", "2026-09-15")]);
        let cycle = |date| shadow_cycle_on(dir, &config, &client, "scheduled", date);
        // First read, six qualifying reads, Sunday sweep, seventh observation.
        assert!(cycle(day(11, 22)).new_messages > 0);
        for date in 23..=30 {
            let report = cycle(day(11, date));
            assert_eq!(report.skipped_unchanged, 0, "Nov {date}");
            assert_eq!(report.rooms[0].would_skip, date != 29);
        }
        let before = opens_and_reads(&driver);
        let read = state::LastRead::load(dir);
        let failures = RoomsFailing::load(dir);
        let ids = std::fs::read(dir.join("dedupe.json")).unwrap();
        let skipped = cycle(day(12, 1));
        assert_eq!(skipped.skipped_unchanged, 1);
        assert!(skipped.rooms.is_empty());
        assert_eq!(opens_and_reads(&driver), before);
        assert_eq!(state::LastRead::load(dir), read);
        assert_eq!(RoomsFailing::load(dir), failures);
        assert_eq!(std::fs::read(dir.join("dedupe.json")).unwrap(), ids);
        state::set_paused(dir, true).unwrap();
        assert!(!should_unclaim_interrupted_daily(&config, &skipped, dir));
        state::set_paused(dir, false).unwrap();
        assert_eq!(
            shadow_cycle_on(dir, &config, &client, "manual", day(12, 1))
                .rooms
                .len(),
            1
        );
        assert_eq!(cycle(day(12, 2)).skipped_unchanged, 1);
        // A missed Sunday must force a read the next time the Mac wakes.
        assert_eq!(cycle(day(12, 7)).rooms.len(), 1);
        assert_eq!(cycle(day(12, 8)).skipped_unchanged, 1);
        assert_eq!(cycle(day(12, 13)).rooms.len(), 1);
        set_chats(&driver, &[("Quiet", "2026-12-14")]);
        std::fs::write(
            format!("{}.read.Quiet", driver.display()),
            read_dump(
                "Quiet",
                &[("Robin", "new activity", "11:20", Some("2026-12-14"))],
            ),
        )
        .unwrap();
        assert_eq!(cycle(day(12, 14)).new_messages, 1);
    }

    #[test]
    fn skip_unchanged_counts_observations_and_sweeps_in_the_configured_zone() {
        // Both rooms start on Sunday. At the second instant it is Monday
        // in Kiritimati, but still Sunday in New York and Seoul.
        for (zone, monday) in [("Pacific/Kiritimati", true), ("America/New_York", false)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client, driver) = native_rig(dir, &["Quiet"]);
            config.timezone = Some(jiff::tz::TimeZone::get(zone).unwrap());
            config.collect.skip_unchanged = true;
            set_chats(&driver, &[("Quiet", "2026-09-15")]);
            config.test_now = Some(state::parse_rfc3339("2026-11-29T09:00:00Z").unwrap());
            assert!(native_cycle(dir, &config, &client, &[]).new_messages > 0);
            let mut history = SkipHistory::begin(&config, dir).unwrap();
            history.clean.insert("quiet".into(), SHADOW_RUNS - 1);
            history.save(dir);

            config.test_now = Some(state::parse_rfc3339("2026-11-29T13:00:00Z").unwrap());
            let observed = native_cycle(dir, &config, &client, &[]);
            assert_eq!(observed.rooms[0].would_skip, monday, "{zone}");
            let last = state::LastRead::load(dir).date_of("quiet", "Quiet");
            assert_eq!(last, Some(day(11, if monday { 30 } else { 29 })), "{zone}");
            let next = native_cycle(dir, &config, &client, &[]);
            assert_eq!(next.skipped_unchanged, usize::from(monday), "{zone}");
            assert_eq!(opens_of(&driver, "Quiet"), if monday { 2 } else { 3 });
        }
    }

    #[test]
    fn skip_unchanged_always_opens_photo_rooms_even_with_qualified_history() {
        for files_allowed in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (mut config, client) = night_photo_rig(dir, false, true);
            config.collect.skip_unchanged = true;
            config.chats[0].files_allowed = files_allowed;
            let driver = client.driver();
            set_chats(driver, &[(BUDDY, "2026-09-15")]);
            std::fs::write(
                format!("{}.read.{BUDDY}.once", driver.display()),
                read_dump(BUDDY, &[("Ari", "earlier", "08:00", Some("2026-10-08"))]),
            )
            .unwrap();
            let first = night_photo_cycle(dir, &config, &client);
            assert_eq!(first.new_messages, 1);
            let mut history = SkipHistory::begin(&config, dir).unwrap();
            history
                .clean
                .insert(first.rooms[0].slug.clone(), SHADOW_RUNS);
            history.save(dir);

            // The sidebar is unchanged, but this read has a new photo.
            let second = night_photo_cycle(dir, &config, &client);
            assert_eq!(second.skipped_unchanged, 0);
            assert!(second.rooms[0].would_skip);
            assert_eq!(opens_of(driver, BUDDY), 2);
            assert_eq!(second.new_messages, 2);
            assert_eq!(second.files_captured, u32::from(files_allowed));
            assert_eq!(second.files_failed, 0);
        }
    }

    #[test]
    fn skip_unchanged_discards_unsafe_or_interrupted_observations() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = native_rig(dir, &["Quiet"]);
        config.collect.skip_unchanged = true;
        set_chats(&driver, &[("Quiet", "2026-09-15")]);
        shadow_cycle(dir, &config, &client, "scheduled");
        let qualify = |cfg: &Config| {
            let mut history = SkipHistory::begin(cfg, dir).unwrap();
            history.clean.insert("quiet".into(), SHADOW_RUNS);
            history.save(dir);
        };
        qualify(&config);
        state::set_paused(dir, true).unwrap();
        let paused = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            true,
            &mut |_| {},
            Some(Box::new(OneFileUi {
                downloads: dir.to_path_buf(),
            })),
        );
        assert!(paused.paused && should_unclaim_interrupted_daily(&config, &paused, dir));
        state::set_paused(dir, false).unwrap();
        assert!(!dir.join(SKIP_HISTORY).exists());
        std::fs::write(dir.join(SKIP_HISTORY), "{broken").unwrap();
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").rooms.len(),
            1
        );
        qualify(&config);
        config.read_limit += 1;
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").rooms.len(),
            1
        );
        qualify(&config);
        std::fs::write(
            format!("{}.chats", driver.display()),
            r#"{"error":"scan failed"}"#,
        )
        .unwrap();
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").rooms.len(),
            1
        );
        assert!(!dir.join(SKIP_HISTORY).exists());
        set_chats(&driver, &[("Quiet", "2026-09-15")]);
        std::fs::write(
            format!("{}.read.Quiet", driver.display()),
            read_dump("Quiet", &[("Robin", "missed", "10:15", Some("2026-10-01"))]),
        )
        .unwrap();
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").new_messages,
            1
        );
        assert!(!dir.join(SKIP_HISTORY).exists());
        qualify(&config);
        config.collect.skip_unchanged = false;
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").rooms.len(),
            1
        );
        assert!(!dir.join(SKIP_HISTORY).exists());
    }

    #[test]
    fn shadow_pool_is_private_and_independent_of_stale_retries() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("would-skip-dumps");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..20 {
            std::fs::write(dir.join(format!("0000-{i:02}.json")), b"{}").unwrap();
        }
        save_stale_dumps(tmp.path(), "test", &[]).unwrap();
        save_dump_pool(&dir, None, &[serde_json::json!({})]).unwrap();
        assert!(!dir.join("0000-00.json").exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 20);
        assert_eq!(
            std::fs::read_dir(tmp.path().join("stale-dumps"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let newest = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .max()
            .unwrap();
        assert_eq!(
            newest.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn shadow_copy_failure_is_logged_without_changing_filing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &["Busy"]);
        shadow_cycle(dir, &config, &client, "scheduled");
        std::fs::write(dir.join("would-skip-dumps"), b"blocked").unwrap();
        std::fs::write(
            format!("{}.read.Busy", driver.display()),
            read_dump(
                "Busy",
                &[("fixture", "new marker", "09:00", Some("2026-12-30"))],
            ),
        )
        .unwrap();
        let report = shadow_cycle(dir, &config, &client, "scheduled");
        assert!(report.rooms[0].would_skip);
        assert_eq!(report.new_messages, 1);
        assert!(!report.collection_blocked);
        assert!(report.rooms[0].error.is_none());
        assert_eq!(log_count(dir, "cannot save would-skip structure"), 1);
        assert_eq!(
            shadow_cycle(dir, &config, &client, "scheduled").new_messages,
            0
        );
        assert_eq!(log_count(dir, "cannot save would-skip structure"), 1);
    }

    /// Shadow: every room is opened exactly as before, the
    /// rooms the rule would skip are marked, only successful reads date the
    /// room, the end line names a would-skip room with news, and a quiet
    /// would-skip room's dedupe state is untouched.
    #[test]
    fn a_shadow_cycle_opens_every_room_and_records_the_decision() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &["Quiet", "Busy", "Broken"]);
        set_open_reply(&driver, "Broken", Some(REFUSED));

        let first = shadow_cycle(dir, &config, &client, "scheduled");
        assert!(
            first.rooms.iter().all(|room| !room.would_skip),
            "never read yet"
        );
        let copies = dir.join("would-skip-dumps");
        assert!(!copies.exists(), "first reads do not qualify");
        let read_on = day(MONDAY.0, MONDAY.1);
        let last_read = state::LastRead::load(dir);
        let dated: Vec<(&str, &str, jiff::civil::Date)> = last_read
            .rooms
            .iter()
            .map(|(slug, room)| (slug.as_str(), room.name.as_str(), room.date))
            .collect();
        assert_eq!(
            dated,
            [("busy", "Busy", read_on), ("quiet", "Quiet", read_on)]
        );
        assert_eq!(
            log_count(
                dir,
                "skip-unchanged shadow: cycle start: would skip 0 of 3 rooms"
            ),
            1
        );

        // Busy gets a new message; every row still says Sep 15.
        std::fs::write(
            format!("{}.read.Busy", driver.display()),
            read_dump(
                "Busy",
                &[("Hana Seo", "a new one", "09:00", Some("2026-12-30"))],
            ),
        )
        .unwrap();
        let dedupe_of = |room: &str| {
            let raw = std::fs::read_to_string(dir.join("dedupe.json")).unwrap();
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            (
                value["rings"][room].clone(),
                value["high_water"][room].clone(),
                value["resume"][room].clone(),
            )
        };
        let quiet_before = dedupe_of("Quiet");
        assert!(quiet_before
            .0
            .as_array()
            .is_some_and(|ring| !ring.is_empty()));
        assert!(quiet_before.1.is_string());
        let calls_before = opens_and_reads(&driver).len();

        let second = shadow_cycle(dir, &config, &client, "scheduled");
        let calls: Vec<String> = opens_and_reads(&driver)[calls_before..].to_vec();
        let first_calls: Vec<String> = opens_and_reads(&driver)[..calls_before].to_vec();
        assert_eq!(calls, first_calls, "the same opens and reads as before");
        assert_eq!(second.skipped_unchanged, 0);
        assert!(!dir.join(SKIP_HISTORY).exists());
        assert_eq!(log_count(dir, "skip-unchanged:"), 0);
        let flags: Vec<(&str, bool)> = second
            .rooms
            .iter()
            .map(|room| (room.chat.as_str(), room.would_skip))
            .collect();
        assert_eq!(flags, [("Quiet", true), ("Busy", true), ("Broken", false)]);
        assert!(second.rooms[1].new > 0);
        let paths: Vec<_> = std::fs::read_dir(&copies)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            paths.len(),
            1,
            "only the room with a new envelope qualifies"
        );
        let saved = std::fs::read_to_string(&paths[0]).unwrap();
        for marker in [
            "Busy",
            "Quiet",
            "a new one",
            "Hana Seo",
            "09:00",
            "2026-12-30",
        ] {
            assert!(!saved.contains(marker));
        }
        let value: serde_json::Value = serde_json::from_str(&saved).unwrap();
        let rows = &value["dumps"][0]["rows"];
        assert_eq!(rows[0]["date_separator"], true);
        assert_eq!(rows[1]["time_source"], 1);
        assert_eq!(quiet_before, dedupe_of("Quiet"));
        assert!(!state::LastRead::load(dir).rooms.contains_key("broken"));
        assert_eq!(
            log_count(
                dir,
                "skip-unchanged shadow: cycle start: would skip 2 of 3 rooms"
            ),
            1
        );
        assert_eq!(
            log_count(
                dir,
                "skip-unchanged shadow: would skip 2 of 3 rooms; 1 had news: [busy]"
            ),
            1
        );

        // A manual collection decides nothing.
        let manual = shadow_cycle(dir, &config, &client, "manual");
        assert!(manual.rooms.iter().all(|room| !room.would_skip));
        assert_eq!(
            log_count(
                dir,
                "skip-unchanged shadow: would skip 0 of 3 rooms; 0 had news: []"
            ),
            2
        );
    }

    /// No cycle chats pass, no decision: every room is opened unmarked.
    #[test]
    fn a_failed_chats_pass_decides_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = native_rig(dir, &["Quiet"]);
        shadow_cycle(dir, &config, &client, "scheduled");
        std::fs::write(
            format!("{}.chats", driver.display()),
            r#"{"error":"list unreadable"}"#,
        )
        .unwrap();
        let report = shadow_cycle(dir, &config, &client, "scheduled");
        assert!(!report.rooms[0].would_skip);
        assert_eq!(
            log_count(
                dir,
                "would skip 0 of 1 rooms (the cycle chats pass failed, so no room qualifies)"
            ),
            1
        );
    }

    /// A file pass of `files` rows (`notes-<i>.pdf`, saved at once on
    /// `Save`) that runs `on_scroll` first.
    struct ClockFileUi {
        downloads: std::path::PathBuf,
        files: u32,
        save_button: Option<bool>,
        on_scroll: Box<dyn Fn()>,
        /// What each `Save` press replies, besides saving the file.
        reply: files::PressReply,
        /// Fails the listing with this error.
        list_error: Option<String>,
    }

    fn clock_ui(downloads: std::path::PathBuf, files: u32) -> ClockFileUi {
        ClockFileUi {
            downloads,
            files,
            save_button: None,
            on_scroll: Box::new(|| {}),
            reply: files::PressReply::default(),
            list_error: None,
        }
    }

    impl RoomFileUi for ClockFileUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            (self.on_scroll)();
            Ok(())
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<files::RowSnapshot>, String> {
            if let Some(err) = &self.list_error {
                return Err(err.clone());
            }
            Ok((0..self.files)
                .map(|index| files::RowSnapshot {
                    index,
                    native_sender: None,
                    save_error: None,
                    texts: vec![
                        "Hana Seo".to_string(),
                        format!("notes-{index}.pdf"),
                        "Size: 1.0KB".to_string(),
                        "오후 3:13".to_string(),
                    ]
                    .into_iter()
                    .chain(self.save_button.map(|_| "Expiry : ~12/31/2099".to_string()))
                    .collect(),
                    has_save: self.save_button.unwrap_or(true),
                })
                .collect())
        }

        fn press_save(
            &self,
            _room: &str,
            file: &files::FileRow,
        ) -> Result<files::PressReply, String> {
            let row_index = file.index;
            std::fs::write(
                self.downloads.join(format!("notes-{row_index}.pdf")),
                [b'x'; 1024],
            )
            .map(|_| self.reply.clone())
            .map_err(|err| err.to_string())
        }

        fn close_window(&self, _room: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// One scheduled cycle over Quiet with files on, today the Monday.
    fn files_shadow_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        ui: impl RoomFileUi + 'static,
        honor_pause: bool,
    ) -> RoomCycleCount {
        TEST_TODAY.with(|today| today.set(Some(day(MONDAY.0, MONDAY.1))));
        let mut report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            &mut RuntimeInfo::default(),
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            honor_pause,
            &mut |_| {},
            Some(Box::new(ui)),
        );
        report.rooms.remove(0)
    }

    #[test]
    fn attachment_list_outcomes_identify_the_room_and_surface_only_errors_in_status() {
        for (case, detail) in [
            ("prepare", "Cannot read attachment history"),
            ("finish", "Attachment history changed"),
            (
                "success",
                "attachments linked=0 unlinked=0 expired=0 unavailable=1",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
            let list = pending_export_attachment(&config, "Quiet", false);
            let mut ui = clock_ui(downloads, 0);
            if case == "prepare" {
                std::fs::write(&list, "private-message-z").unwrap();
            } else if case == "finish" {
                ui.on_scroll =
                    Box::new(move || std::fs::write(&list, "private-message-z").unwrap());
            }
            let mut runtime = RuntimeInfo::default();
            let report = poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                &mut runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| Ok(false),
                false,
                &mut |_| {},
                Some(Box::new(ui)),
            );
            assert!(report.rooms[0].read > 0);
            let expected = format!("files Quiet: {detail}");
            assert_eq!(log_count(dir, &expected), 1, "{case}");
            let status = heartbeat(&config, dir, &runtime);
            let error = status["last_error"].as_str().unwrap_or_default();
            assert_eq!(error.contains(&expected), case != "success", "{case}");
            assert!(!error.to_lowercase().contains("preview again"));
            assert_eq!(error.contains("next collection pass"), case != "success");
            assert_eq!(
                state::LastRead::load(dir)
                    .date_of("quiet", "Quiet")
                    .is_some(),
                case == "success"
            );
            for private in ["private-message-z", "sample-z.pdf"] {
                assert_eq!(log_count(dir, private), 0);
                assert!(!error.contains(private));
            }
        }
    }

    #[test]
    fn skip_unchanged_file_room_saves_when_the_button_appears() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        config.collect.skip_unchanged = true;
        set_chats(client.driver(), &[("Quiet", "2026-09-15")]);
        let dump = include_str!("../fixtures/native/file-and-link.json")
            .replace("샘플 자료방", "Quiet")
            .replace("회의자료_초안.pdf", "notes-0.pdf");
        std::fs::write(format!("{}.read.Quiet", client.driver().display()), dump).unwrap();
        let cycle = |has_save| {
            let mut ui = clock_ui(downloads.clone(), 1);
            ui.save_button = Some(has_save);
            files_shadow_cycle(dir, &config, &client, ui, false)
        };
        let first = cycle(false);
        assert!(first.new > 0 && first.files == 0);
        assert_eq!(log_count(dir, "no_save=1"), 1);
        // Even stale proof must never allow skipping a granted file room.
        let mut history = SkipHistory::begin(&config, dir).unwrap();
        history.clean.insert("quiet".into(), SHADOW_RUNS);
        history.save(dir);
        let second = cycle(true);
        assert!(second.would_skip && second.new == 0);
        assert_eq!(second.files, 1);
        assert!(!dir.join(SKIP_HISTORY).exists());
        assert_eq!(cycle(true).files, 0);
        let lines =
            std::fs::read_to_string(config.sync_root().join("media/captured.jsonl")).unwrap();
        assert_eq!(lines.lines().count(), 1);
        let saved: serde_json::Value = serde_json::from_str(&lines).unwrap();
        assert!(saved["message_id"].is_string());
    }

    #[test]
    fn text_and_handled_files_advance_last_read_only_when_every_row_is_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, _) = dialog_rig(dir, &["Quiet"]);
        let driver = client.driver();
        let dump = include_str!("../fixtures/native/file-and-link.json")
            .replace("샘플 자료방", "Quiet")
            .replace("회의자료_초안.pdf", "sample-a.pdf")
            .replace("박마루", "Sample A")
            .replace("9/25/2026", "9/25/2099");
        std::fs::write(format!("{}.read.Quiet", driver.display()), dump).unwrap();
        seed_last_read(dir);
        let mut ring = files::FileRing::load(dir);
        let key = files::file_key(
            "Quiet",
            Some("Sample A"),
            Some("오후 3:13"),
            "sample-a.pdf",
            "1.2MB",
        );
        ring.record("Quiet", &key);
        ring.save(dir).unwrap();

        // Even with no visible Save, unread children could hide a file.
        // The next pass reads the same text row completely.
        let file = serde_json::json!({
            "index": 0, "buttons": ["Save"], "has_save": true, "complete": true,
            "texts": ["Sample A", "sample-a.pdf", "Expiry : ~9/25/2099", "Size: 1.2MB", "오후 3:13"]
        });
        let tail = r#"{"index":2,"texts":["오후 3:22"],"has_save":false,"complete":true}"#;
        for (complete, expected) in [(false, day(11, 20)), (true, day(MONDAY.0, MONDAY.1))] {
            let mut text = serde_json::json!({
                "index": 1, "texts": ["오후 3:20"], "has_save": false, "complete": complete
            });
            if !complete {
                text["incomplete"] = serde_json::json!({
                    "reason": "attribute_failed", "role": "AXTextArea",
                    "attribute": "AXChildren", "error": "failure"
                });
            }
            std::fs::write(
                format!("{}.rows", driver.display()),
                format!("{file}\n{text}\n{tail}\n"),
            )
            .unwrap();
            let ui = files::AxHelperUi {
                binary: driver.to_path_buf(),
                snapshot_dir: None,
                accept_nonfriend_warning: false,
            };
            let room = files_shadow_cycle(dir, &config, &client, ui, false);
            assert!(room.error.is_none(), "{room:?}");
            assert_eq!((room.read, room.files, room.files_failed), (3, 0, 0));
            assert_eq!(
                state::LastRead::load(dir).date_of("quiet", "Quiet"),
                Some(expected)
            );
        }
        assert_eq!(log_count(dir, "listed=1 already=1"), 2);
        assert_eq!(log_count(dir, "row 1 skipped (incomplete row)"), 1);
        assert!(!driver_args(driver)
            .iter()
            .any(|line| line.starts_with("press-save ")));
    }

    /// A read that starts before midnight and whose files pass ends after it
    /// is dated the day the read started.
    #[test]
    fn a_read_across_midnight_is_dated_the_day_it_started() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        let mut ui = clock_ui(downloads, 1);
        ui.on_scroll = Box::new(|| TEST_TODAY.with(|today| today.set(Some(day(11, 24)))));
        let room = files_shadow_cycle(dir, &config, &client, ui, false);
        assert_eq!(room.files, 1, "{room:?}");
        assert_eq!(
            state::LastRead::load(dir).date_of("quiet", "Quiet"),
            Some(day(MONDAY.0, MONDAY.1))
        );
    }

    /// Files left by `per_cycle_limit` leave the room undated.
    #[test]
    fn a_capped_files_pass_leaves_the_room_undated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        config.files.per_cycle_limit = 1;
        let ui = clock_ui(downloads, 2);
        let room = files_shadow_cycle(dir, &config, &client, ui, false);
        assert_eq!(room.files, 1, "{room:?}");
        assert!(room.error.is_none(), "{room:?}");
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);
    }

    /// A files pass a pause stopped leaves the room undated.
    #[test]
    fn a_paused_files_pass_leaves_the_room_undated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        let state_dir = dir.to_path_buf();
        let mut ui = clock_ui(downloads, 1);
        ui.on_scroll = Box::new(move || state::set_paused(&state_dir, true).unwrap());
        let room = files_shadow_cycle(dir, &config, &client, ui, true);
        assert_eq!(room.files, 0, "{room:?}");
        assert!(room.error.is_none(), "{room:?}");
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);
    }

    /// A slug that passes to another room does not carry the date over;
    /// names compare in NFC; an old-shape file reads as never read.
    #[test]
    fn a_reused_slug_does_not_inherit_the_read_date() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut last_read = state::LastRead::default();
        // "정원" composed; the lookup below uses its decomposed form.
        last_read.record("room-1", "정원", day(11, 22));
        last_read.save(dir).unwrap();
        let loaded = state::LastRead::load(dir);
        let decomposed: String = unicode_normalization::UnicodeNormalization::nfd("정원").collect();
        assert_ne!(decomposed, "정원");
        assert_eq!(loaded.date_of("room-1", &decomposed), Some(day(11, 22)));
        assert_eq!(loaded.date_of("room-1", "정원 모임"), None);
        assert_eq!(loaded.date_of("room-2", "정원"), None);

        std::fs::write(
            state::LastRead::path(dir),
            r#"{"rooms": {"room-1": "2026-11-22"}}"#,
        )
        .unwrap();
        assert_eq!(state::LastRead::load(dir), state::LastRead::default());
    }

    /// Lines about a successful outcome are notes, not errors: an
    /// adopted file and an accepted non-friend warning leave the room dated,
    /// and both still reach the log.
    #[test]
    fn an_adopted_file_or_an_accepted_warning_leaves_the_room_dated() {
        for accepted in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
            let mut ui = clock_ui(downloads.clone(), 1);
            if accepted {
                ui.reply = files::PressReply {
                    dialog: Some(files::SaveDialog {
                        owner: "sheet".to_string(),
                        role: "AXSheet".to_string(),
                        buttons: vec!["Cancel".to_string(), "OK".to_string()],
                        ..Default::default()
                    }),
                    confirmed: Some(true),
                    ..Default::default()
                };
            } else {
                // Already downloaded: adopted without pressing Save.
                std::fs::write(downloads.join("notes-0.pdf"), [b'x'; 1024]).unwrap();
            }
            let room = files_shadow_cycle(dir, &config, &client, ui, false);
            assert_eq!(room.files, 1, "{accepted}: {room:?}");
            assert_eq!(
                state::LastRead::load(dir).date_of("quiet", "Quiet"),
                Some(day(MONDAY.0, MONDAY.1)),
                "{accepted}"
            );
            let note = if accepted {
                "files Quiet: Save for \"notes-0.pdf\" in Quiet: accepted the non-friend download warning"
            } else {
                "files Quiet: adopted "
            };
            assert_eq!(log_count(dir, note), 1, "{accepted}");
        }
    }

    /// A real files-pass error with no failed file still leaves the room
    /// undated.
    #[test]
    fn a_files_pass_error_leaves_the_room_undated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        let mut ui = clock_ui(downloads, 1);
        ui.list_error = Some("listing timed out".to_string());
        let room = files_shadow_cycle(dir, &config, &client, ui, false);
        assert_eq!((room.files, room.files_failed), (0, 0), "{room:?}");
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);
        assert_eq!(
            log_count(
                dir,
                "files Quiet: list file rows in Quiet: listing timed out"
            ),
            1
        );
    }

    /// The read-complete rule as a table: anything not positively complete is not.
    #[test]
    fn the_read_complete_table() {
        let ring = files::FileRing::default();
        let collected =
            |report: &files::CaptureReport| files::room_collected(report, &ring, "Quiet");
        let done = files::CaptureReport::default();
        let with = |change: fn(&mut files::CaptureReport)| {
            let mut report = files::CaptureReport::default();
            change(&mut report);
            report
        };
        assert!(collected(&done));
        assert!(
            collected(&with(|r| r.notes.push("adopted".into()))),
            "a note is no error"
        );
        for (name, report) in [
            ("stopped", with(|r| r.stopped = true)),
            ("capped", with(|r| r.capped = 1)),
            ("failed", with(|r| r.failed = 1)),
            ("pending", with(|r| r.pending = 1)),
            ("awaiting", with(|r| r.awaiting = 1)),
            ("scroll failed", with(|r| r.scroll_failed = true)),
            ("error", with(|r| r.errors.push("list failed".into()))),
        ] {
            assert!(!collected(&report), "{name}");
        }
        assert!(read_complete(true, true, false, None), "files off, no pass");
        assert!(read_complete(true, true, true, Some(true)));
        assert!(!read_complete(true, true, true, Some(false)));
        assert!(
            !read_complete(true, true, false, Some(false)),
            "a pass that ran counts"
        );
        assert!(!read_complete(true, true, true, None), "files on, no pass");
        assert!(
            !read_complete(false, true, false, None),
            "transcript not read"
        );
        assert!(
            !read_complete(true, false, false, None),
            "an envelope not written"
        );
        assert!(!read_complete(false, true, true, Some(true)));
    }

    /// Files enabled but no pass could run (no download directory): the
    /// room is not dated.
    #[test]
    fn files_enabled_without_a_pass_leaves_the_room_undated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        config.files.download_dir = None;
        let room = files_shadow_cycle(dir, &config, &client, clock_ui(downloads, 1), false);
        assert!(room.read > 0 && room.error.is_none(), "{room:?}");
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);
    }

    /// A rendered dump with no message in it, and a dump the driver reported
    /// not rendered, are not a read transcript; the same rig with a
    /// rendered dump is dated.
    #[test]
    fn an_empty_or_not_rendered_read_leaves_the_room_undated() {
        let separators = r#"{"chat":"Quiet","transcript":{"x":24,"y":391,"w":760,"h":692},"rows":[
            {"index":0,"frame":{"x":24,"y":400,"w":760,"h":28},"items":[{"role":"AXTextArea","value":"2026-11-20"}]},
            {"index":1,"frame":{"x":24,"y":470,"w":760,"h":28},"items":[{"role":"AXTextArea","value":"2026-11-21"}]}]}"#;
        let mut not_ready: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/native/one-to-one-en.json")).unwrap();
        not_ready["chat"] = "Quiet".into();
        not_ready["ready"] = false.into();
        let rendered = {
            let mut dump = not_ready.clone();
            dump["ready"] = true.into();
            dump.to_string()
        };
        for (name, dump, dated) in [
            ("empty", separators.to_string(), false),
            ("not rendered", not_ready.to_string(), false),
            ("rendered", rendered, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let (config, client, driver) = native_rig(dir, &["Quiet"]);
            std::fs::write(format!("{}.read.Quiet", driver.display()), dump).unwrap();
            let report = shadow_cycle(dir, &config, &client, "scheduled");
            assert!(
                report.rooms[0].error.is_none(),
                "{name}: {:?}",
                report.rooms[0]
            );
            assert_eq!(
                state::LastRead::load(dir)
                    .date_of("quiet", "Quiet")
                    .is_some(),
                dated,
                "{name}"
            );
        }
    }

    /// A file ring that cannot be saved after the room's pass leaves the
    /// room undated, even when the pass itself had nothing to do.
    #[test]
    fn an_unsaved_file_ring_leaves_the_room_undated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        // Fail the write after the initial read. An unreadable store at
        // startup would prevent the file pass from running at all.
        let ring = dir.join("files.json");
        let mut ui = clock_ui(downloads, 0);
        ui.on_scroll = Box::new(move || {
            if ring.is_file() {
                std::fs::remove_file(&ring).unwrap();
            }
            std::fs::create_dir_all(&ring).unwrap();
        });
        let list = pending_export_attachment(&config, "Quiet", false);
        let before = std::fs::read(&list).unwrap();
        let room = files_shadow_cycle(dir, &config, &client, ui, false);
        assert_eq!(std::fs::read(&list).unwrap(), before);
        assert!(room.read > 0 && room.error.is_none(), "{room:?}");
        assert_eq!(log_count(dir, "cannot persist file ring after Quiet"), 1);
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);
    }

    /// A pending press of `name` in Quiet, made `days_ago` days back.
    fn seed_pending(dir: &Path, name: &str, days_ago: i64) {
        let mut ring = files::FileRing::load(dir);
        ring.add_pending(
            "Quiet",
            files::PendingFile {
                key: format!("earlier-{name}"),
                slug: "quiet".to_string(),
                sender: Some("Hana Seo".to_string()),
                time_raw: Some("3:13 PM".to_string()),
                name: name.to_string(),
                size_bytes: Some(1024),
                size_label: "1.0KB".to_string(),
                // These tests age the press itself, independent of the calendar.
                expiry: None,
                pressed_at: state::fmt_time(
                    &(state::now_local() - jiff::Span::new().days(days_ago)),
                ),
                pressed_at_is_start: true,
                message_id: None,
                awaiting: None,
                dialog: None,
            },
        );
        ring.save(dir).unwrap();
    }

    #[test]
    fn a_recent_pending_press_survives_after_the_old_fixture_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, _, downloads) = dialog_rig(dir, &["Quiet"]);
        seed_pending(dir, "late.pdf", 0);
        let mut ring = files::FileRing::load(dir);
        let later = jiff::civil::Date::new(2028, 6, 5).unwrap();
        let report = files::reconcile_pending(&mut ring, &downloads, &config.sync_root(), later);
        assert_eq!((report.still_pending, report.expired), (1, 0));
    }

    fn seed_last_read(dir: &Path) {
        let mut last_read = state::LastRead::default();
        last_read.record("quiet", "Quiet", day(11, 20));
        last_read.save(dir).unwrap();
    }

    /// A file pending from an earlier cycle keeps the room undated, an
    /// earlier date included, however clean its pass; the cycle it arrives
    /// in dates the room.
    #[test]
    fn a_file_pending_from_an_earlier_cycle_keeps_the_room_undated_until_it_arrives() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        seed_last_read(dir);
        seed_pending(dir, "late.pdf", 0);

        let list = pending_export_attachment(&config, "Quiet", false);
        let before = std::fs::read(&list).unwrap();
        let room = files_shadow_cycle(dir, &config, &client, clock_ui(downloads.clone(), 0), false);
        assert_eq!(std::fs::read(&list).unwrap(), before);
        assert!(room.read > 0 && room.error.is_none(), "{room:?}");
        assert!(!files::FileRing::load(dir).room_settled("Quiet"));
        assert_eq!(state::LastRead::load(dir).date_of("quiet", "Quiet"), None);

        std::fs::write(downloads.join("late.pdf"), [b'x'; 1024]).unwrap();
        files_shadow_cycle(dir, &config, &client, clock_ui(downloads, 0), false);
        let item: serde_json::Value =
            serde_json::from_slice(&std::fs::read(list).unwrap()).unwrap();
        assert_eq!(item["status"], "unavailable");
        assert!(files::FileRing::load(dir).room_settled("Quiet"));
        assert_eq!(
            state::LastRead::load(dir).date_of("quiet", "Quiet"),
            Some(day(MONDAY.0, MONDAY.1))
        );
    }

    /// A pending file that never arrived is dropped and pressed again on the
    /// next open, so the room owes it: the drop removes the room's
    /// earlier date, the mark survives a cycle that does not open the room
    /// and one whose pass is cut by the cap, and only a pass that runs to its
    /// end dates the room again.
    #[test]
    fn a_dropped_file_undates_the_room_until_a_pass_runs_to_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, downloads) = dialog_rig(dir, &["Quiet"]);
        let driver = dir.join("agent-kakao-driver");
        seed_last_read(dir);
        seed_pending(dir, "lost.pdf", 4);
        let undated = || {
            state::LastRead::load(dir)
                .date_of("quiet", "Quiet")
                .is_none()
        };

        // Dropped at cycle start; the room's open is refused.
        set_open_reply(&driver, "Quiet", Some(REFUSED));
        let room = files_shadow_cycle(dir, &config, &client, clock_ui(downloads.clone(), 2), false);
        assert!(room.error.is_some(), "{room:?}");
        assert_eq!(log_count(dir, "\"lost.pdf\" in Quiet never arrived"), 1);
        assert!(undated());
        let ring = files::FileRing::load(dir);
        assert!(ring.pending_for("Quiet").is_empty());
        assert!(!ring.room_settled("Quiet"), "the mark is persisted");

        // Opened, but the cap leaves a file: still owed.
        set_open_reply(&driver, "Quiet", None);
        let mut capped = config.clone();
        capped.files.per_cycle_limit = 1;
        let room = files_shadow_cycle(dir, &capped, &client, clock_ui(downloads.clone(), 2), false);
        assert_eq!(room.files, 1, "{room:?}");
        assert!(undated());
        assert!(!files::FileRing::load(dir).room_settled("Quiet"));

        // A pass that handles every loaded row clears it.
        let room = files_shadow_cycle(dir, &config, &client, clock_ui(downloads, 2), false);
        assert_eq!(room.files, 1, "{room:?}");
        assert!(files::FileRing::load(dir).room_settled("Quiet"));
        assert!(!undated());
    }
    // -----------------------------------------------------------------
    // Long messages

    const LONG_ROOM: &str = "Sample Long Notes";
    /// The long-message fixture's `rows_sha256`: DriverCore's
    /// `rowsFingerprint` over its invented rows.
    const LONG_ROWS: &str = "00a304225bf3e292aeb3360db0f226c97452c042c4cb491c36e343d4408289ce";

    /// `native_rig` over `rooms` whose `LONG_ROOM` reads the long-message
    /// fixture, and the envelope that fixture's message `n` gets, built from
    /// the preview as the cycle builds it.
    fn long_rig(dir: &Path, rooms: &[&str]) -> (Config, KakaoClient, std::path::PathBuf) {
        let (config, client, driver) = native_rig(dir, rooms);
        std::fs::write(
            format!("{}.read.{LONG_ROOM}", driver.display()),
            include_str!("../fixtures/native/long-message.json"),
        )
        .unwrap();
        (config, client, driver)
    }

    fn long_envelope(config: &Config, n: usize) -> kakao::Envelope {
        let dump = crate::native::parse_dump(include_str!("../fixtures/native/long-message.json"))
            .unwrap();
        let read = crate::native::extract_messages(&dump, config.read_limit);
        kakao::build_envelope(
            LONG_ROOM,
            &build_slug_map(config, &config.sync_root()).unwrap()[LONG_ROOM],
            &read.messages[n],
            &state::now_local(),
            1,
            kakao::ENGINE_NATIVE,
        )
    }

    /// The envelope on the bus at `envelope`'s path, if any.
    fn filed_at(envelope: &kakao::Envelope, config: &Config) -> Option<serde_json::Value> {
        let raw = std::fs::read_to_string(envelope_path(&config.sync_root(), envelope)).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn set_expand_seq(driver: &Path, replies: &[String]) {
        let lines: String = replies.iter().map(|reply| format!("{reply}\n")).collect();
        std::fs::write(format!("{}.expand.seq", driver.display()), lines).unwrap();
    }

    fn expanded(text: &str) -> String {
        serde_json::json!({"ok": true, "text": text, "dialog_ms": 350}).to_string()
    }

    fn expand_calls(driver: &Path) -> usize {
        driver_args(driver)
            .iter()
            .filter(|line| line.starts_with("expand "))
            .count()
    }

    /// One files-off cycle whose file UI records the windows it closes.
    fn long_cycle(
        dir: &Path,
        config: &Config,
        client: &KakaoClient,
        runtime: &mut RuntimeInfo,
    ) -> (CycleReport, Vec<String>) {
        let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let report = poll_once_with_guard(
            config,
            &config.managed_chats(),
            client,
            dir,
            runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(ClosingUi {
                closed: closed.clone(),
            })),
        );
        let closed = closed.take();
        (report, closed)
    }

    #[test]
    fn setup_sample_leaves_the_latest_preview_for_the_first_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = long_rig(dir, &[LONG_ROOM]);
        let mut dump: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/native/long-message.json")).unwrap();
        let rows = dump["rows"].as_array_mut().unwrap();
        rows.truncate(2);
        // Two identical complete messages precede the preview. Setup must
        // choose the second occurrence with its normal cycle ID.
        let body = rows[0]["items"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|item| item["role"] == "AXTextArea")
            .unwrap();
        body["value"] = serde_json::json!("Complete reply");
        rows.insert(1, rows[0].clone());
        rows[1]["index"] = 1.into();
        rows[2]["index"] = 2.into();
        std::fs::write(
            format!("{}.read.{LONG_ROOM}", driver.display()),
            dump.to_string(),
        )
        .unwrap();
        let read = client
            .read_native(LONG_ROOM, config.read_limit, false, None)
            .unwrap();
        assert_eq!(read.messages.len(), 3);
        assert_eq!(read.messages[2].long_preview_row, Some(2));
        let root = config.sync_root();
        let slug = &build_slug_map(&config, &root).unwrap()[LONG_ROOM];
        let sample = setup_sample(&read, LONG_ROOM, slug, config.read_limit).unwrap();
        let saved = write_envelope(&root, &sample).unwrap();
        let original = std::fs::read(&saved).unwrap();
        assert_eq!(expand_calls(&driver), 0);

        let preview = long_envelope(&config, 1);
        let full = format!(
            "{} and the final paragraph.",
            preview.message.text.trim_end_matches('…')
        );
        set_expand_seq(&driver, &[expanded(&full)]);
        let mut runtime = RuntimeInfo::default();
        let (first, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(expand_calls(&driver), 1);
        assert_eq!(first.new_messages, 2);
        let whole = filed_at(&preview, &config).unwrap();
        assert_eq!(whole["message"]["text"], full);
        assert!(whole["message"].get("text_truncated").is_none());
        let second = kakao::build_envelope(
            LONG_ROOM,
            slug,
            &read.messages[1],
            &state::now_local(),
            2,
            kakao::ENGINE_NATIVE,
        );
        assert_eq!(sample.message.id, second.message.id);
        assert_eq!(std::fs::read(saved).unwrap(), original);
        assert_eq!(
            long_cycle(dir, &config, &client, &mut runtime)
                .0
                .new_messages,
            0
        );
        assert_eq!(expand_calls(&driver), 1);
    }

    /// Files off: the first long message
    /// expands and is filed with its whole text under the preview's id; the
    /// second's expansion is refused, so its preview is filed marked
    /// `text_truncated`, and is not tried again; a quiet cycle then files
    /// nothing and presses nothing. The read keeps its window for the
    /// expansions and the close path closes it.
    #[test]
    fn a_long_message_is_filed_once_with_its_whole_text_under_the_previews_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = long_rig(dir, &[LONG_ROOM]);
        let (first, second) = (long_envelope(&config, 0), long_envelope(&config, 1));
        let preview = first.message.text.clone();
        let full = format!(
            "{} and the rest of the plan.",
            preview.trim_end_matches('…')
        );
        set_expand_seq(
            &driver,
            &[
                expanded(&full),
                r#"{"error":"[REFUSED] 0 buttons below the preview have the long-message shape, not 1 (row 1, 'Sample Long Notes')"}"#.to_string(),
            ],
        );
        let mut runtime = RuntimeInfo::default();

        let (report, closed) = long_cycle(dir, &config, &client, &mut runtime);
        assert!(!report.collection_blocked);
        assert_eq!((report.rooms[0].read, report.rooms[0].new), (5, 5));
        assert_eq!(closed, [LONG_ROOM]);
        let args = driver_args(&driver);
        let read = args.iter().find(|line| line.starts_with("read ")).unwrap();
        assert!(read.contains("--keep-window"), "{args:?}");
        let calls: Vec<&String> = args
            .iter()
            .filter(|line| line.starts_with("expand "))
            .collect();
        assert_eq!(calls.len(), 2, "{args:?}");
        use sha2::{Digest, Sha256};
        let hash: String = Sha256::digest(preview.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            calls[0],
            &format!(
                "expand {LONG_ROOM} --index 0 --limit 30 --rows-sha256 {LONG_ROWS} --preview-sha256 {hash}"
            )
        );
        // No message text in the driver's arguments.
        assert!(
            !args.iter().any(|line| line.contains("Workshop plan")),
            "{args:?}"
        );
        assert!(calls[1].contains(" --index 1 --limit 30 "), "{calls:?}");

        let whole = filed_at(&first, &config).unwrap();
        assert_eq!(whole["message"]["id"], first.message.id.as_str());
        assert_eq!(whole["message"]["text"], full.as_str());
        assert!(whole["message"].get("text_truncated").is_none(), "{whole}");
        let cut = filed_at(&second, &config).unwrap();
        assert_eq!(cut["message"]["id"], second.message.id.as_str());
        assert_eq!(cut["message"]["text"], second.message.text.as_str());
        assert_eq!(cut["message"]["text_truncated"], true);
        // The other rows are not long messages: never expanded or marked.
        for n in 2..5 {
            let other = filed_at(&long_envelope(&config, n), &config).unwrap();
            assert!(other["message"].get("text_truncated").is_none(), "{other}");
        }
        assert_eq!(
            log_count(dir, "expand Sample Long Notes: row 0: whole text read ("),
            1
        );
        assert_eq!(
            log_count(
                dir,
                "expand Sample Long Notes: row 1: driver refused: agent-kakao-driver expand: [REFUSED] 0 buttons"
            ),
            1
        );
        assert_eq!(
            log_count(dir, "filing the 500-character preview with text_truncated"),
            1
        );
        // Logs carry no message text.
        let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
        assert!(!log.contains("Workshop plan"), "{log}");

        let (quiet, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(quiet.new_messages, 0);
        assert_eq!(expand_calls(&driver), 2);
    }

    /// A write failure also stops later expansions until the retry.
    #[test]
    fn a_failed_write_of_an_expanded_message_files_the_whole_text_on_the_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = long_rig(dir, &[LONG_ROOM]);
        let (first, second) = (long_envelope(&config, 0), long_envelope(&config, 1));
        let whole = |envelope: &kakao::Envelope| {
            format!("{} and more.", envelope.message.text.trim_end_matches('…'))
        };
        let replies = [expanded(&whole(&first)), expanded(&whole(&second))];
        let day = envelope_path(&config.sync_root(), &first)
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::create_dir_all(day.parent().unwrap()).unwrap();
        std::fs::write(&day, b"").unwrap();
        set_expand_seq(&driver, &replies);
        let mut runtime = RuntimeInfo::default();

        let (failed, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(failed.rooms[0].new, 0);
        assert_eq!(expand_calls(&driver), 1);

        std::fs::remove_file(&day).unwrap();
        set_expand_seq(&driver, &replies);
        let (retry, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(retry.rooms[0].new, 5);
        assert_eq!(expand_calls(&driver), 3);
        for envelope in [&first, &second] {
            let on_bus = filed_at(envelope, &config).unwrap();
            assert_eq!(on_bus["message"]["id"], envelope.message.id.as_str());
            assert_eq!(on_bus["message"]["text"], whole(envelope).as_str());
        }

        let (quiet, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(quiet.new_messages, 0);
        assert_eq!(expand_calls(&driver), 3);

        // Even with the local ring gone, the published preview IDs still
        // identify the expanded messages. Do not reopen either dialog.
        std::fs::remove_file(dir.join("dedupe.json")).unwrap();
        let (recovered, _) = long_cycle(dir, &config, &client, &mut runtime);
        assert_eq!(recovered.new_messages, 0);
        assert_eq!(expand_calls(&driver), 3);
        assert_eq!(
            filed_at(&first, &config).unwrap()["message"]["text"],
            whole(&first)
        );
    }

    /// `[DIALOG_LEFT_OPEN]` files that message's preview marked, tries
    /// no further expansion in the room, skips its files pass and its window
    /// close, and blocks the cycle before the next room, naming the step.
    #[test]
    fn a_dialog_left_open_skips_the_files_pass_and_blocks_the_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = long_rig(dir, &[LONG_ROOM, BUDDY]);
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        for chat in &mut config.chats {
            chat.files_allowed = true;
        }
        config.files = crate::config::FilesConfig {
            enabled: true,
            download_dir: Some(downloads.display().to_string()),
            ..Default::default()
        };
        set_expand_seq(
            &driver,
            &[r#"{"error":"[DIALOG_LEFT_OPEN] the long-message dialog (a window titled 'Window') did not close within 1 s of pressing its close button, or has none ('Sample Long Notes'): close it in KakaoTalk, then the relay retries the cycle by itself"}"#.to_string()],
        );
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut runtime = RuntimeInfo::default();
        let report = poll_once_with_guard(
            &config,
            &config.managed_chats(),
            &client,
            dir,
            &mut runtime,
            Duration::ZERO,
            &NO_FOCUS_WAIT,
            |_| Ok(false),
            false,
            &mut |_| {},
            Some(Box::new(DialogUi {
                scroll_error: None,
                press_error: None,
                reply: None,
                calls: calls.clone(),
            })),
        );
        assert!(report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(report.rooms[0].new, 5);
        assert!(calls.take().is_empty(), "no scroll, listing, Save or close");
        assert_eq!(expand_calls(&driver), 1);
        assert_eq!(opens_of(&driver, BUDDY), 0);
        for n in [0, 1] {
            let cut = filed_at(&long_envelope(&config, n), &config).unwrap();
            assert_eq!(cut["message"]["text_truncated"], true, "{cut}");
        }
        assert_eq!(
            log_count(
                dir,
                "row 1: not tried: an earlier expansion in this room may have left its dialog open"
            ),
            1
        );
        assert_eq!(
            log_count(
                dir,
                "files Sample Long Notes: pass skipped and room windows left open: "
            ),
            1
        );
        let block = runtime.block_logged.clone().unwrap();
        assert!(
            block.starts_with(
                "expand Sample Long Notes: agent-kakao-driver expand: [DIALOG_LEFT_OPEN] "
            ),
            "{block}"
        );
        assert!(
            block.ends_with("then the relay retries the cycle by itself"),
            "{block}"
        );
        assert!(RoomsFailing::load(dir).rooms.is_empty());
    }

    /// A KakaoTalk AXDialog window open before the cycle (a long
    /// message's window left open by an earlier cycle) fails the chats-tab
    /// guard, which runs before its stray close (`kakao_window::DIALOG_OPEN`):
    /// the cycle blocks with the step, reads no room, closes no window and
    /// gives the files pass no input. Once the dialog is gone the next cycle
    /// runs and the block is over.
    #[test]
    fn a_dialog_open_before_the_cycle_blocks_it_until_it_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = long_rig(dir, &[LONG_ROOM, BUDDY]);
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        for chat in &mut config.chats {
            chat.files_allowed = true;
        }
        config.files = crate::config::FilesConfig {
            enabled: true,
            download_dir: Some(downloads.display().to_string()),
            ..Default::default()
        };
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let dialog_open = std::cell::Cell::new(true);
        let guards = std::cell::Cell::new(0);
        let mut runtime = RuntimeInfo::default();
        let cycle = |runtime: &mut RuntimeInfo| {
            poll_once_with_guard(
                &config,
                &config.managed_chats(),
                &client,
                dir,
                runtime,
                Duration::ZERO,
                &NO_FOCUS_WAIT,
                |_| {
                    guards.set(guards.get() + 1);
                    if dialog_open.get() {
                        Err(format!(
                            "chats-tab guard: 1:2: execution error: {} (-2700)",
                            crate::kakao_window::DIALOG_OPEN
                        ))
                    } else {
                        Ok(false)
                    }
                },
                false,
                &mut |_| {},
                Some(Box::new(DialogUi {
                    scroll_error: None,
                    press_error: None,
                    reply: None,
                    calls: calls.clone(),
                })),
            )
        };

        let blocked = cycle(&mut runtime);
        assert!(blocked.collection_blocked);
        assert!(blocked.rooms.is_empty());
        assert_eq!(guards.get(), GUARD_ATTEMPTS);
        assert!(
            calls.borrow().is_empty(),
            "no scroll, listing, Save or close"
        );
        assert_eq!(opens_of(&driver, LONG_ROOM) + opens_of(&driver, BUDDY), 0);
        assert_eq!(expand_calls(&driver), 0);
        let block = runtime.block_logged.clone().unwrap();
        assert!(block.contains("[DIALOG_OPEN]"), "{block}");
        assert!(
            block.contains("close it in KakaoTalk; collection resumes by itself"),
            "{block}"
        );

        dialog_open.set(false);
        let refused = r#"{"error":"[REFUSED] 0 buttons below the preview have the long-message shape, not 1"}"#;
        set_expand_seq(&driver, &vec![refused.to_string(); 2]);
        let resumed = cycle(&mut runtime);
        assert!(!resumed.collection_blocked);
        assert_eq!(resumed.rooms.len(), 2);
        assert_eq!(resumed.rooms[0].new, 5);
        assert!(runtime.block_logged.is_none());
    }

    /// A read from a driver that prints no `rows_sha256` cannot pin
    /// its rows: nothing is expanded, the previews are filed marked, and
    /// the cycle is not blocked.
    #[test]
    fn a_read_without_a_rows_fingerprint_expands_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (config, client, driver) = long_rig(dir, &[LONG_ROOM]);
        let fixture = include_str!("../fixtures/native/long-message.json");
        let line = format!(" \"rows_sha256\": \"{LONG_ROWS}\",\n");
        assert!(fixture.contains(&line));
        std::fs::write(
            format!("{}.read.{LONG_ROOM}", driver.display()),
            fixture.replace(&line, ""),
        )
        .unwrap();
        let (report, closed) = long_cycle(dir, &config, &client, &mut RuntimeInfo::default());
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms[0].new, 5);
        assert_eq!(closed, [LONG_ROOM]);
        assert_eq!(expand_calls(&driver), 0);
        for n in [0, 1] {
            let cut = filed_at(&long_envelope(&config, n), &config).unwrap();
            assert_eq!(cut["message"]["text_truncated"], true, "{cut}");
        }
        assert_eq!(
            log_count(
                dir,
                "not tried: the read carried no rows_sha256; update the driver"
            ),
            2
        );
    }

    /// With `collect.expand_long` off and files off, reads close their
    /// own window as before and previews are filed unmarked.
    #[test]
    fn with_expand_long_off_nothing_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut config, client, driver) = long_rig(dir, &[LONG_ROOM]);
        config.collect.expand_long = false;
        let (report, closed) = long_cycle(dir, &config, &client, &mut RuntimeInfo::default());
        assert_eq!(report.rooms[0].new, 5);
        assert!(closed.is_empty());
        let args = driver_args(&driver);
        assert!(
            !args.iter().any(|line| line.contains("--keep-window")),
            "{args:?}"
        );
        assert_eq!(expand_calls(&driver), 0);
        let preview = filed_at(&long_envelope(&config, 0), &config).unwrap();
        assert!(
            preview["message"].get("text_truncated").is_none(),
            "{preview}"
        );
    }
}
