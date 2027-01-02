//! Capture file attachments from a managed room.
//!
//! KakaoTalk for Mac has no auto-download, but every file bubble in a chat
//! window is an accessibility table row carrying the sender, filename,
//! expiry and size as static texts plus a real `Save` button. Pressing that
//! button drops a friend's file into KakaoTalk's `Download to:` folder with
//! no dialog, so one cycle per room is: scroll to the bottom, enumerate rows,
//! press `Save` on rows we have not captured yet, and append one manifest
//! line per file that landed. KakaoTalk downloads sequentially, so a press
//! whose file has not arrived within [`QUICK_ARRIVAL`] is parked as pending
//! and resolved later by [`reconcile_pending`] rather than waited on.
//!
//! A file from someone who is not a friend can open a confirmation dialog
//! after `Save` instead. With `files.accept_nonfriend_warning` (on by
//! default) the driver answers the exact non-friend download warning
//! observed in the English UI itself (`OK` once, see `press-save` in the driver)
//! and replies `confirmed: true`; that press is then an ordinary one. For
//! every other dialog, or a warning not confirmed gone after `OK`, the driver
//! reports a sheet on the room's window or a new dialog window seen right
//! after the press, and the relay leaves it to the operator: the press
//! is parked as pending with `awaiting: "confirmation"`, nothing more is
//! pressed in that room, the room's window is left open, and `/api/status`
//! lists the file; `reconcile_pending` collects it once the operator's answer
//! lands it. Until then the room gets no file input at all; after 3 days (an
//! unanswered, declined or closed dialog alike) the file moves into the
//! captured ring and is not offered again. Apart from that one `OK`, nothing
//! presses, cancels or closes a dialog. The guards are the driver's
//! `press-save` and `scroll-bottom`, which refuse while the room's window has
//! a sheet or any KakaoTalk window is modal, whatever the relay knows, its
//! `close`, which refuses on that window's own sheet, and the relay's window
//! closes, which skip rooms with an awaiting entry (the poller's close path)
//! or every stray window while one awaits (the chats-tab guard); the skips
//! in this pass only save calls.
//!
//! `Save As` opens a panel and is never pressed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::command_output::{self, OutputLimits};
use crate::config::FilesConfig;
use crate::state;

pub(crate) mod outstanding;
pub(crate) mod photos;

pub const PHOTO_REVIEW_STEP: &str = "Inspect the menu, download folder and state/photo-pending.json. Move the journal aside only after review. Do not repeat the press.";

/// Local status can precede the next heartbeat. Never read journal contents.
pub fn photo_review(state_dir: &Path) -> Option<&'static str> {
    photos::pending(state_dir).then_some(photos::REVIEW)
}

/// Schema tag of every line in `media/captured.jsonl`.
pub const MANIFEST_SCHEMA: &str = "kakao-file/v1";
/// Captured keys kept per room in `state/files.json`.
pub const FILE_RING_CAPACITY: usize = 2000;
/// How long one `Save` press is given to land the file before the key is
/// parked as pending. KakaoTalk downloads sequentially, so everything queued
/// behind a large file arrives minutes later and no per-file wait can cover
/// it; `reconcile_pending` picks those up instead.
pub const QUICK_ARRIVAL: Duration = Duration::from_secs(3);
/// Download folder poll interval while waiting for a saved file.
const DOWNLOAD_POLL: Duration = Duration::from_millis(300);
/// A pending entry whose file never showed up is dropped after this many
/// days: the press did not take and the row is long gone.
const PENDING_MAX_AGE_DAYS: i64 = 3;
/// Older entries recorded when the driver returned. Keep their original
/// allowance for files that landed during the call.
const LEGACY_PRESS_WINDOW: Duration = Duration::from_secs(60);
/// Pre-press adoption (see `adopt_existing_file`) refuses a candidate file
/// older than this: a much older same-name file is a leftover, not today's
/// attachment.
const ADOPT_MAX_AGE_DAYS: u64 = 3;
/// `PendingFile::awaiting` of a press whose `Save` opened a confirmation
/// dialog the operator has to answer.
pub const AWAITING_CONFIRMATION: &str = "confirmation";
/// A timed-out Save may have opened a dialog; protect its owner until the file lands.
pub const AWAITING_PRESS_UNKNOWN: &str = "press-result-unknown";
/// The driver's refusal while the room's window has a dialog on it.
const DIALOG_OPEN: &str = "a dialog is open on the room's window";
const SAVE_ROW_CHANGED: &str = "[SAVE_ROW_CHANGED] file row no longer matches";
const OUTDATED_DRIVER: &str = "[OUTDATED_DRIVER]";
const MAX_ROW_RELISTS: usize = 2;
/// Native accessibility driver (`helpers/agent-kakao-driver`), looked up by
/// this name.
pub const DRIVER_NAME: &str = "agent-kakao-driver";
/// The driver or one of its Accessibility calls reached its time bound.
pub const DRIVER_TIMEOUT: &str = "[TIMEOUT]";
/// The same binary's earlier name. Still accepted as a
/// `files.helper` value; a binary of that name is no longer run.
pub const LEGACY_DRIVER_NAME: &str = "axhelper";
/// Listing a room's rows is the one helper call that walks the whole table.
const HELPER_ROWS_TIMEOUT: Duration = Duration::from_secs(30);
/// Every other helper call is a single press, scroll or close.
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
/// `press-save` also watches 1.5 s for a confirmation dialog, then reads it
/// and saves a snapshot of it (2 s at most). A cut-off call after the
/// press would count a pressed file as failed and press it again.
const PRESS_SAVE_TIMEOUT: Duration = Duration::from_secs(20);
/// Bounded but generous: the `rows` reply is one JSON line per row, but the
/// `read` dump is one object covering up to 60 rows of subtree.
/// Output limits retain the TAIL, so a dump clipped here would fail to parse
/// as JSON rather than lose its oldest rows.
const HELPER_OUTPUT_LIMITS: OutputLimits = OutputLimits::new(4 * 1024 * 1024, 8192);
/// Verified size must be within this fraction of the label's byte count.
const SIZE_TOLERANCE: f64 = 0.05;
/// A hint for following senders on older rows without a Save button.
/// On a Save row, position identifies the filename regardless of extension.
const FILE_EXTENSIONS: &[&str] = &[
    "pdf", "hwpx", "hwp", "docx", "doc", "xlsx", "xls", "pptx", "ppt", "zip", "txt", "csv", "jpeg",
    "jpg", "png", "gif", "mp4", "mp3", "json", "md", "mov", "pages", "key", "7z", "rtf", "tar",
    "gz",
];

// ---------------------------------------------------------------------------
// Row parsing

/// One accessibility table row as the UI layer returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSnapshot {
    /// Position in the flattened row list; the handle `press_save` needs.
    pub index: u32,
    /// Static text values inside the row, in tree order.
    pub texts: Vec<String>,
    /// Whether a `Save` button lives inside this row.
    pub has_save: bool,
    /// An incomplete or ambiguous row cannot be used for adoption or Save.
    pub save_error: Option<RowSaveError>,
    /// Native sender, including an explicit unknown. Absent on older drivers.
    pub native_sender: Option<String>,
}

/// The original reason groups repeated skips. Details only describe
/// the first observation and never determine whether Save is permitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSaveError {
    kind: &'static str,
    details: String,
}

/// A file bubble resolved from one row plus its surrounding context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub index: u32,
    pub sender: Option<String>,
    pub time_raw: Option<String>,
    pub name: String,
    pub expiry: Option<Date>,
    pub size_label: String,
    pub size_bytes: Option<u64>,
}

/// True when the text ends in a known attachment extension. A hint, not a
/// gate: see `FILE_EXTENSIONS`.
fn has_known_extension(text: &str) -> bool {
    let trimmed = text.trim();
    let Some((stem, ext)) = trimmed.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty() && FILE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

/// True for `3:13 PM`, `오후 3:13`, `14:05` and friends, also when an unread
/// count is joined to the clock by a newline or comma.
fn is_time(text: &str) -> bool {
    let mut core = crate::kakao::strip_unread_prefix(text.trim());
    for prefix in ["오전", "오후"] {
        if let Some(rest) = core.strip_prefix(prefix) {
            core = rest.trim_start();
        }
    }
    for suffix in ["AM", "PM", "am", "pm", "오전", "오후"] {
        if let Some(rest) = core.strip_suffix(suffix) {
            core = rest.trim_end();
        }
    }
    let Some((hour, minute)) = core.split_once(':') else {
        return false;
    };
    (1..=2).contains(&hour.len())
        && minute.len() == 2
        && hour.bytes().all(|b| b.is_ascii_digit())
        && minute.bytes().all(|b| b.is_ascii_digit())
}

/// Texts that can name a sender: not empty, not a clock, not a bubble
/// separator, not an unread count, not the filename.
fn is_sender_candidate(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed != "·"
        && !is_time(trimmed)
        && !crate::kakao::is_unread_count(trimmed)
        && !has_known_extension(trimmed)
        && !is_expiry_text(trimmed)
}

/// Only the whole annotation counts. Both label words and date ranges can
/// appear in a filename, including a filename with no extension.
pub(crate) fn is_expiry_text(text: &str) -> bool {
    expiry_parts(text).is_some()
}

/// True for a `Size: ...` / `크기: ...` label.
fn is_size_text(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.split_once(':').is_some_and(|(head, _)| {
        let head = head.trim();
        head.eq_ignore_ascii_case("size") || head == "크기"
    })
}

/// True for a text that a file row's filename/sender search must skip: the
/// `·` bubble separator, empty, a clock time, an unread count shown on its
/// own (it drains, so as a sender it would flip the capture key), an
/// expiry label, or a size label.
pub(crate) fn is_row_noise(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.is_empty()
        || trimmed == "·"
        || is_time(trimmed)
        || crate::kakao::is_unread_count(trimmed)
        || is_expiry_text(trimmed)
        || is_size_text(trimmed)
        || parse_size(trimmed).is_some()
}

/// Drop a leading `Size:` / `크기:` label, keeping the value only.
fn strip_size_label(text: &str) -> &str {
    let trimmed = text.trim();
    match trimmed.split_once(':') {
        Some((head, rest)) if head.trim().eq_ignore_ascii_case("size") || head.trim() == "크기" => {
            rest.trim()
        }
        _ => trimmed,
    }
}

/// `36.5KB` -> 37376. Units are 1024-based (verified: a 36.5KB label was
/// 37,376 bytes on disk). A `Size: ` prefix and a space before the unit are
/// tolerated.
pub fn parse_size(label: &str) -> Option<u64> {
    let text = strip_size_label(label);
    let unit_start = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = text.split_at(unit_start);
    let number: f64 = number.trim().parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
        "B" => 1.0,
        "KB" => 1024.0,
        "MB" => 1024.0 * 1024.0,
        "GB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

// Even an impossible calendar date is still a metadata label.
fn expiry_parts(text: &str) -> Option<[&str; 3]> {
    let text = text.trim();
    let token = match text
        .strip_prefix("Expiry")
        .or_else(|| text.strip_prefix("만료"))
    {
        Some(rest) => {
            let rest = rest.trim_start();
            let date = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('~'))?
                .trim();
            date.strip_prefix('~').unwrap_or(date).trim()
        }
        None => text.strip_prefix('~')?.trim(),
    };
    if !token
        .bytes()
        .all(|c| c.is_ascii_digit() || matches!(c, b'/' | b'.' | b'-'))
    {
        return None;
    }
    let mut parts = token.split(['/', '.', '-']).filter(|part| !part.is_empty());
    let date = [parts.next()?, parts.next()?, parts.next()?];
    parts.next().is_none().then_some(date)
}

/// `Expiry : ~8/26/2026` -> 2026-08-26. Also handles `만료 : ~2026.8.26`
/// and `~2026-08-26`: a four-digit first component means year-first,
/// otherwise the US month/day/year order is assumed.
pub fn parse_expiry(text: &str) -> Option<Date> {
    let parts = expiry_parts(text)?;
    let mut nums = [0i16; 3];
    for (slot, part) in nums.iter_mut().zip(parts) {
        *slot = part.parse().ok()?;
    }
    let (year, month, day) = if nums[0] >= 1000 {
        (nums[0], nums[1], nums[2])
    } else {
        (nums[2], nums[0], nums[1])
    };
    Date::new(year, month.try_into().ok()?, day.try_into().ok()?).ok()
}

/// Resolve the file rows of one window snapshot.
///
/// The last non-metadata label on a Save row is the filename. A sender
/// can have an extension, or even the same name as the file. The driver's
/// final check uses the same positions (tests/fixtures/save-labels.json).
/// A row without Save can still update the carried sender on older dumps.
///
/// The native reader resolves the side, sender and clock over the complete
/// conversation. For older snapshots only adjacent attachments can share a
/// sender. An intervening text without geometry breaks that inference.
///
/// A file bubble's accessibility row nests an inner row that owns the
/// buttons, and that inner row can surface the same sender/name/expiry/size
/// texts as its parent; `SystemEventsUi` stops its own text/button search at
/// a nested row boundary to avoid this, but as a second line of defence a
/// `Save`-owning row whose texts are byte-identical to the row right before
/// it (which also had `Save`) is dropped here rather than counted as a
/// second attachment. A repeat separated by any other row — the real
/// "sent twice" case — is not affected by this and is still captured and
/// numbered by `capture_room`.
pub fn parse_rows(rows: &[RowSnapshot]) -> Vec<FileRow> {
    let times: Vec<Option<String>> = rows
        .iter()
        .map(|row| {
            row.texts
                .iter()
                .find(|text| is_time(text))
                .map(|text| row_time(text))
        })
        .collect();
    let mut out = Vec::new();
    let mut last_sender: Option<String> = None;
    for (position, row) in rows.iter().enumerate() {
        if row.save_error.is_some() {
            last_sender = None;
            continue;
        }
        if row.has_save
            && position > 0
            && rows[position - 1].has_save
            && rows[position - 1].save_error.is_none()
            && rows[position - 1].texts == row.texts
        {
            continue;
        }
        if !row.has_save {
            // A separate clock belongs to the preceding bubble, not a new speaker.
            if row.texts.iter().any(|text| is_time(text))
                && row.texts.iter().all(|text| is_row_noise(text))
            {
                continue;
            }
            last_sender = None;
            if let Some(name_index) = row.texts.iter().position(|text| has_known_extension(text)) {
                if let Some(sender) = row.texts[..name_index]
                    .iter()
                    .rev()
                    .find(|text| is_sender_candidate(text))
                {
                    last_sender = Some(sender.trim().to_string());
                }
            }
            continue;
        }
        let mut labels = row.texts.iter().rev().filter(|text| !is_row_noise(text));
        let Some(name) = labels.next() else {
            continue;
        };
        let sender = labels.next().map(|text| text.trim().to_string());
        last_sender = match row.native_sender.as_deref() {
            Some(crate::kakao::UNKNOWN_AUTHOR) => None,
            Some(author) => Some(author.to_owned()),
            None => sender.or(last_sender),
        };
        let mut sizes = row
            .texts
            .iter()
            .filter(|s| is_size_text(s) || parse_size(s).is_some());
        let (size_label, size_bytes) = match (sizes.next(), sizes.next()) {
            (Some(text), None) => parse_size(text)
                .map(|bytes| (strip_size_label(text).to_string(), Some(bytes)))
                .unwrap_or_default(),
            _ => Default::default(),
        };
        out.push(FileRow {
            index: row.index,
            sender: last_sender.clone(),
            time_raw: nearest_time(&times, position).map(str::to_string),
            name: name.trim().to_string(),
            // Complete expiry labels were already excluded from the filename candidates.
            expiry: row.texts.iter().find_map(|text| parse_expiry(text)),
            size_label,
            size_bytes,
        });
    }
    out
}

/// A row's time text as stored in `time_raw`: trimmed, and for an unread
/// count fused with the time only the time, exactly as
/// `strip_unread_prefix` returns it (no whitespace normalization), so a
/// fused row and the same row once its count drains hash to the same
/// capture key. A neighbouring row whose nearest time is now a fixed label
/// takes that time and so gets a new capture key (an accepted one-time
/// re-emission).
fn row_time(text: &str) -> String {
    crate::kakao::strip_unread_prefix(text.trim()).to_string()
}

/// The time of the row itself, or of the closest row that has one. Ties go
/// to the later row: KakaoTalk prints a bubble group's timestamp below it.
fn nearest_time(times: &[Option<String>], position: usize) -> Option<&str> {
    if let Some(own) = times.get(position).and_then(Option::as_deref) {
        return Some(own);
    }
    let mut best: Option<(usize, &str)> = None;
    for (index, time) in times.iter().enumerate() {
        let Some(time) = time else { continue };
        let distance = index.abs_diff(position);
        if best.is_none_or(|(best_distance, _)| distance <= best_distance) {
            best = Some((distance, time.as_str()));
        }
    }
    best.map(|(_, time)| time)
}

/// sha256 hex of `room|sender|time|name|size` — the capture key, in the same
/// style as `kakao::message_hash`. Absent parts hash as empty strings.
pub fn file_key(
    room: &str,
    sender: Option<&str>,
    time_raw: Option<&str>,
    name: &str,
    size_label: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        room,
        sender.unwrap_or_default(),
        time_raw.unwrap_or_default(),
        name,
        size_label,
    ] {
        hasher.update(part.as_bytes());
        hasher.update(b"|");
    }
    format!("{:x}", hasher.finalize())
}

// Length prefixes keep separators inside names distinct from field boundaries.
fn stable_key(room: &str, name: &str, size: &str, expiry: &str) -> String {
    let name: String = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .nfc()
        .collect();
    let mut hash = Sha256::new();
    for part in [room, &name, size, expiry] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("v2:{:x}", hash.finalize())
}

fn occurrence(counts: &mut HashMap<String, u32>, base: String) -> String {
    let count = counts.entry(base.clone()).or_default();
    *count += 1;
    numbered(base, *count)
}

fn numbered(base: String, count: u32) -> String {
    if count == 1 {
        base
    } else {
        format!("{base}#{count}")
    }
}

// ---------------------------------------------------------------------------
// Captured-key ring, persisted to state/files.json

/// A `Save` that was pressed but whose file had not landed yet. KakaoTalk
/// downloads one file at a time, so a small file queued behind a 35 MB one
/// arrives minutes later. The key is parked here (in `files.json`, so it
/// survives a restart) and `reconcile_pending` promotes it once the file
/// shows up; everything the manifest line needs travels along, because the
/// row it came from will not be listed again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFile {
    pub key: String,
    pub slug: String,
    pub sender: Option<String>,
    pub time_raw: Option<String>,
    pub name: String,
    pub size_bytes: Option<u64>,
    pub size_label: String,
    /// `YYYY-MM-DD`, as in the manifest.
    pub expiry: Option<String>,
    /// Save request time in RFC3339 with a local offset, to the second.
    /// Ordinary entries age out after [`PENDING_MAX_AGE_DAYS`].
    pub pressed_at: String,
    /// True for a timestamp taken before calling the driver. Older entries
    /// lack this field and were timed after the call returned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pressed_at_is_start: bool,
    /// The envelope id resolved at press time, written to the manifest
    /// line on promotion. Absent in entries parked before the link existed.
    #[serde(default)]
    pub message_id: Option<String>,
    /// [`AWAITING_CONFIRMATION`] when the press opened a dialog the operator
    /// has to answer, or [`AWAITING_PRESS_UNKNOWN`] for an uncertain timeout;
    /// absent for a download that is only queued.
    /// Promoted like any other pending entry; aged out into the captured
    /// ring, so a declined file is not offered again. An unknown press never ages out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<String>,
    /// What that dialog showed, for the operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<SaveDialog>,
}

/// A window or sheet the driver saw right after a `Save` press: a sheet
/// on the room's window (`owner` "sheet"), a new window ("window") or a new
/// sheet on the main window ("main_sheet"), with its static texts and button
/// labels. `titled` says whether it has a title, never which.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveDialog {
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub subrole: Option<String>,
    #[serde(default)]
    pub titled: bool,
    #[serde(default)]
    pub texts: Vec<String>,
    #[serde(default)]
    pub buttons: Vec<String>,
}

/// The driver's `press-save` reply: `{"ok":true}` plus, when something
/// showed within its watch, a confirmation `dialog` (the press then waits on
/// the operator) or an `observed` window or sheet that is not one (recorded
/// only), and the path of its redacted `snapshot`. `confirmed` is present
/// only when `--accept-nonfriend-warning` pressed `OK` on the dialog: true
/// once its sheet was gone, false when it stayed. A driver without the flag
/// never sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct PressReply {
    #[serde(default)]
    pub dialog: Option<SaveDialog>,
    #[serde(default)]
    pub observed: Option<SaveDialog>,
    #[serde(default)]
    pub snapshot: Option<String>,
    #[serde(default)]
    pub confirmed: Option<bool>,
}

// A manifest write can survive the loss of the following files.json update.
// Keep the proof separately, under the same writer lock as the append. The
// local index contains no paths, room titles or raw file metadata.
const RECEIPTS: &str = "file-receipts.json";

#[derive(Debug, Serialize, Deserialize)]
struct FileReceipt {
    captured_at: String,
    identity: String,
    request: String,
}

type Receipts = HashMap<String, Vec<FileReceipt>>;

fn receipt_hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn save_receipts(dir: &Path, receipts: &Receipts) -> Result<(), String> {
    let bytes = serde_json::to_vec(receipts).map_err(|err| err.to_string())?;
    crate::atomic_file::write_atomic_private(&dir.join(RECEIPTS), &bytes).map_err(|err| {
        format!("cannot save {RECEIPTS}: {err}. Check state folder access and retry.")
    })
}

fn load_receipts(dir: &Path) -> Result<Receipts, String> {
    match crate::atomic_file::open_regular(&dir.join(RECEIPTS)) {
        Ok(file) => serde_json::from_reader(std::io::BufReader::new(file)).map_err(|err| {
            format!("cannot read {RECEIPTS}: {err}. Restore the file before retrying capture.")
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Receipts::new()),
        Err(err) => Err(format!(
            "cannot open {RECEIPTS}: {err}. Restore read access before retrying capture."
        )),
    }
}

/// Per-room rolling ring of captured file keys, the file counterpart of
/// `poller::DedupeStore`.
#[derive(Debug, Default)]
pub struct FileRing {
    /// A failed state read must block writes and every Save button, and
    /// protect windows whose pending confirmations cannot be inspected.
    pub(crate) read_error: Option<String>,
    /// The active collection's zone, never persisted in the ring.
    pub(crate) timezone: Option<jiff::tz::TimeZone>,
    receipts: Receipts,
    origins: HashMap<String, String>,
    /// room name -> keys, newest first.
    rings: HashMap<String, VecDeque<String>>,
    // Separate bounds keep both the legacy rollback window and the full
    // stable window. Pending aliases are removed with their original press.
    stable: HashMap<String, VecDeque<String>>,
    // Current room -> stable occurrence -> legacy occurrence. The hashes
    // alone cannot distinguish a renamed room from one reusing its old title.
    stable_owners: HashMap<String, HashMap<String, String>>,
    pending_aliases: HashMap<String, String>,
    seeded: bool,
    /// room name -> presses whose file has not arrived yet.
    pending: HashMap<String, Vec<PendingFile>>,
    /// Paths adopted, promoted, or quick-arrived onto the manifest, so a
    /// later attachment sharing a name is never attributed to the same
    /// physical file twice.
    claimed_paths: HashSet<String>,
    claimed_files: HashMap<String, String>,
    /// Rooms that dropped a pending press whose file never arrived:
    /// the next open presses it again, so the room owes a file until a pass
    /// of it runs to its end.
    dropped: BTreeSet<String>,
    /// Where `load` read the ring from, so `persist` can write it back the
    /// moment a press or a promotion changes it. `None` for a ring built in
    /// memory (tests), which then has nothing to persist to.
    state_dir: Option<PathBuf>,
}

#[derive(Default, Serialize, Deserialize)]
struct FileRingFile {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    origins: HashMap<String, String>,
    rings: HashMap<String, Vec<String>>,
    #[serde(default)]
    stable: HashMap<String, VecDeque<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    stable_owners: HashMap<String, HashMap<String, String>>,
    #[serde(default)]
    pending_aliases: HashMap<String, String>,
    #[serde(default)]
    seeded: bool,
    /// Absent in files written before pressed-but-not-arrived keys were
    /// tracked; an empty map just means nothing is in flight.
    #[serde(default)]
    pending: HashMap<String, Vec<PendingFile>>,
    /// Absent in files written before claimed paths were tracked; an
    /// empty set just means adoption has nothing ruled out yet.
    #[serde(default)]
    claimed_paths: HashSet<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    claimed_files: HashMap<String, String>,
    /// Absent in files written before the field existed; empty means no room owes one.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dropped: BTreeSet<String>,
}

pub(crate) fn renamed_files(dir: &Path, old: &str, new: &str) -> Result<String, String> {
    use crate::room_rename::*;
    let mut file: FileRingFile = read(&dir.join("files.json"))?;
    move_key(&mut file.rings, old, new)?;
    move_key(&mut file.stable, old, new)?;
    move_key(&mut file.stable_owners, old, new)?;
    move_key(&mut file.pending, old, new)?;
    move_origin(&mut file.origins, old, new)?;
    if file.dropped.contains(new) {
        return Err("Destination has unsettled files".into());
    }
    if file.dropped.remove(old) {
        file.dropped.insert(new.to_owned());
    }
    encode(&file)
}

impl FileRing {
    fn zone(&self) -> jiff::tz::TimeZone {
        self.timezone
            .clone()
            .unwrap_or_else(jiff::tz::TimeZone::system)
    }

    fn now(&self) -> jiff::ZonedDateTime {
        jiff::Timestamp::now().to_zoned_datetime(self.zone())
    }

    fn origin<'a>(&'a self, room: &'a str) -> &'a str {
        self.origins.get(room).map_or(room, String::as_str)
    }

    /// A missing or successfully backed-up corrupt snapshot starts fresh.
    /// Any other error leaves the ring unavailable for the entire cycle.
    pub fn load(state_dir: &Path) -> Self {
        let mut empty = Self {
            seeded: true,
            state_dir: Some(state_dir.to_path_buf()),
            ..Self::default()
        };
        match load_receipts(state_dir) {
            Ok(receipts) => empty.receipts = receipts,
            Err(error) => {
                empty.read_error = Some(error);
                return empty;
            }
        }
        let file = match crate::atomic_file::load_snapshot::<FileRingFile>(
            state_dir,
            "files.json",
            "Starting a fresh file ring",
        ) {
            Ok(Some(file)) => file,
            Ok(None) => return empty,
            Err(error) => {
                return Self {
                    read_error: Some(error),
                    ..empty
                }
            }
        };
        let rings = file
            .rings
            .into_iter()
            .map(|(room, keys)| {
                let mut ring: VecDeque<String> = keys.into_iter().collect();
                ring.truncate(FILE_RING_CAPACITY);
                (room, ring)
            })
            .collect();
        let mut stable = file.stable;
        for keys in stable.values_mut() {
            keys.truncate(FILE_RING_CAPACITY);
        }
        // Ignore links that outlived their stable entry, including a
        // snapshot saved with a larger capacity.
        let mut owners = file.stable_owners;
        owners.retain(|room, links| {
            let Some(aliases) = stable.get(room) else {
                return false;
            };
            let retained: HashSet<_> = aliases.iter().collect();
            links.retain(|alias, _| retained.contains(alias));
            !links.is_empty()
        });
        let mut ring = Self {
            read_error: None,
            timezone: None,
            receipts: empty.receipts,
            origins: file.origins,
            rings,
            stable,
            stable_owners: owners,
            pending_aliases: file.pending_aliases,
            pending: HashMap::new(),
            seeded: file.seeded,
            claimed_paths: file.claimed_paths,
            claimed_files: file.claimed_files,
            dropped: file.dropped,
            state_dir: Some(state_dir.to_path_buf()),
        };
        let open_requests: HashSet<_> = file
            .pending
            .values()
            .flatten()
            .map(|entry| receipt_hash(&entry.key))
            .collect();
        let photo_pending = photos::pending(state_dir);
        let before = ring.receipts.len();
        // Retain the previous identity as evidence for an older-mtime
        // replacement. path_claimed excludes only the same occupant.
        ring.claimed_paths
            .retain(|path| match file_identity(Path::new(path)) {
                Ok(identity) => {
                    ring.claimed_files.entry(path.clone()).or_insert(identity);
                    true
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // Only a durable claim for the latest receipt proves that
                    // the append finished. A lost ring update may leave just
                    // an older claim, or no claim at all, even for adoption.
                    let slot = receipt_hash(path);
                    if !photo_pending
                        && ring.receipts.get(&slot).is_some_and(|history| {
                            history.last().is_some_and(|last| {
                                ring.claimed_files.get(path) == Some(&last.identity)
                            }) && !history.iter().any(|r| open_requests.contains(&r.request))
                        })
                    {
                        ring.receipts.remove(&slot);
                    }
                    false
                }
                Err(_) => true,
            });
        if ring.receipts.len() != before {
            if let Err(error) = save_receipts(state_dir, &ring.receipts) {
                state::log_line(state_dir, &error);
            }
        }
        ring.claimed_files
            .retain(|path, _| ring.claimed_paths.contains(path));
        for (room, entries) in file.pending {
            for mut entry in entries {
                // Older pending entries can carry NFD names from the download folder.
                entry.name = entry.name.nfc().collect();
                ring.add_pending(&room, entry);
            }
        }
        ring
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        if let Some(error) = &self.read_error {
            return Err(error.clone());
        }
        let file = FileRingFile {
            origins: self.origins.clone(),
            rings: self
                .rings
                .iter()
                .map(|(room, ring)| (room.clone(), ring.iter().cloned().collect()))
                .collect(),
            stable: self.stable.clone(),
            stable_owners: self.stable_owners.clone(),
            pending_aliases: self.pending_aliases.clone(),
            seeded: self.seeded,
            pending: self.pending.clone(),
            claimed_paths: self.claimed_paths.clone(),
            claimed_files: self.claimed_files.clone(),
            dropped: self.dropped.clone(),
        };
        let json = serde_json::to_string_pretty(&file)
            .map_err(|err| format!("cannot serialize file ring: {err}"))?;
        crate::atomic_file::write_atomic(&state_dir.join("files.json"), json.as_bytes())
    }

    /// Write the ring back where it was loaded from. Called right after every
    /// press and every promotion: the manifest line is durable the moment it
    /// is appended, and a ring that lags behind it across a restart promotes
    /// the same file twice (or presses the same `Save` twice).
    pub fn persist(&self) -> Result<(), String> {
        match &self.state_dir {
            Some(dir) => self.save(dir),
            None => Ok(()),
        }
    }

    /// True for a captured key and for one still pending: a pending key has
    /// had its `Save` pressed already, and pressing twice is exactly what
    /// makes KakaoTalk write a `name (1)` duplicate.
    pub fn contains(&self, room: &str, key: &str) -> bool {
        let rings = if key.starts_with("v2:") {
            &self.stable
        } else {
            &self.rings
        };
        rings
            .get(room)
            .is_some_and(|ring| ring.iter().any(|k| k == key))
            || self.pending_for(room).iter().any(|entry| {
                entry.key == key
                    || self
                        .pending_aliases
                        .get(&entry.key)
                        .is_some_and(|alias| alias == key)
            })
    }

    // Each saved occurrence can cover one row. Reserve exact legacy matches
    // across the whole listing before matching rows whose context drifted.
    fn match_pass(
        &self,
        room: &str,
        files: Vec<FileRow>,
    ) -> Vec<(FileRow, String, Option<String>, bool)> {
        let mut occurrences = HashMap::new();
        let mut rows: Vec<_> = files
            .into_iter()
            .map(|file| {
                let key = occurrence(
                    &mut occurrences,
                    file_key(
                        self.origin(room),
                        file.sender.as_deref(),
                        file.time_raw.as_deref(),
                        &file.name,
                        &file.size_label,
                    ),
                );
                let matched = self.contains(room, &key);
                let base = file.expiry.map(|date| {
                    stable_key(
                        self.origin(room),
                        &file.name,
                        &file.size_label,
                        &date.to_string(),
                    )
                });
                (file, key, base, matched)
            })
            .collect();
        // An exact legacy match can reserve only its own stable occurrence.
        // In particular an earlier press without an expiry has no alias.
        let mut exact: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.3)
            .map(|(index, row)| (row.1.clone(), index))
            .collect();
        let owners = self.stable_owners.get(room);
        let settled = self
            .stable
            .get(room)
            .into_iter()
            .flatten()
            .map(|alias| (alias, owners.and_then(|links| links.get(alias))));
        let pending = self.pending_for(room).iter().filter_map(|p| {
            self.pending_aliases
                .get(&p.key)
                .map(|alias| (alias, Some(&p.key)))
        });
        let mut available: HashMap<&str, usize> = HashMap::new();
        let mut unlinked: HashMap<&str, usize> = HashMap::new();
        for (alias, owner) in settled.chain(pending) {
            let base = alias
                .split_once('#')
                .map_or(alias.as_str(), |(base, _)| base);
            let Some(key) = owner else {
                *unlinked.entry(base).or_default() += 1;
                continue;
            };
            if let Some(&index) = exact.get(key) {
                // The date-free key already fixes the name and size. A different
                // stable base proves a different expiry. Leave that occurrence
                // available in case its sender or displayed time has changed.
                let (_, _, wanted, matched) = &mut rows[index];
                *matched = wanted
                    .as_deref()
                    .is_none_or(|expiry_key| expiry_key == base);
                if *matched {
                    exact.remove(key);
                    continue;
                }
            }
            *available.entry(base).or_default() += 1;
        }
        // A pending press without an alias cannot own a settled entry.
        for press in self.pending_for(room) {
            exact.remove(press.key.as_str());
        }
        // Older files.json snapshots stored the two rings without links.
        // Preserve their conservative reservation only for those entries,
        // so a single old capture cannot hide a genuinely new second file.
        for (_, key, base, matched) in &rows {
            if *matched && exact.contains_key(key) {
                if let Some(count) = base.as_ref().and_then(|b| unlinked.get_mut(b.as_str())) {
                    *count = count.saturating_sub(1);
                }
            }
        }
        for (base, count) in unlinked {
            *available.entry(base).or_default() += count;
        }
        let mut next = HashMap::new();
        for (_, key, stable, matched) in &mut rows {
            if *matched {
                continue;
            }
            let Some(base) = stable.take() else { continue };
            if let Some(count) = available.get_mut(base.as_str()).filter(|n| **n > 0) {
                *count -= 1;
                *matched = true;
                continue;
            }
            // A new press must not overwrite a pending press's key or alias.
            // Start beyond all occurrences in this listing and keep stored keys.
            if self.contains(room, key) {
                let legacy = key
                    .split_once('#')
                    .map_or(key.as_str(), |(base, _)| base)
                    .to_owned();
                while self.contains(room, key) {
                    *key = occurrence(&mut occurrences, legacy.clone());
                }
            }
            let mut alias = occurrence(&mut next, base.clone());
            while self.contains(room, &alias) {
                alias = occurrence(&mut next, base.clone());
            }
            *stable = Some(alias);
        }
        rows
    }

    // Seed only at migration, before the first pass can add partial results
    // of its own. Missing or corrupt state continues to start empty.
    fn seed(&mut self, bus: &Path, today: Date) -> Result<(), String> {
        if let Some(error) = &self.read_error {
            return Err(error.clone());
        }
        if self.seeded {
            return Ok(());
        }
        let path = bus.join("media/captured.jsonl");
        match fs::File::open(path) {
            Ok(file) => self
                .seed_lines(std::io::BufReader::new(file), today)
                .map_err(|err| {
                    format!("manifest read failed: {err}; check bus access before retry")
                })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            Err(err) => {
                return Err(format!(
                    "manifest open failed: {err}; check bus access before retry"
                ))
            }
        }
        // A seed may have taken a provisional ordinal assigned at load.
        self.pending_aliases.clear();
        for (room, entries) in std::mem::take(&mut self.pending) {
            for entry in entries {
                self.add_pending(&room, entry);
            }
        }
        self.seeded = true;
        self.persist()
    }

    fn seed_lines(&mut self, reader: impl std::io::BufRead, today: Date) -> std::io::Result<()> {
        // Restart the numbering each local day. Inserting a key twice is
        // idempotent, so only the largest same-day multiplicity survives.
        let mut nights: HashMap<_, u32> = HashMap::new();
        let mut legacy_counts: HashMap<_, u32> = HashMap::new();
        for entry in current_captures(reader)? {
            if entry.saved_path.is_empty() || entry.name.trim().is_empty() {
                continue;
            }
            let Some(time) = state::parse_rfc3339(&entry.captured_at) else {
                continue;
            };
            // A later occurrence can land while an earlier one failed.
            // Do not fill a known hole from a manifest that lacks ordinals.
            let room = self
                .origins
                .iter()
                .find(|(_, origin)| **origin == entry.chat)
                .map_or_else(|| entry.chat.clone(), |(room, _)| room.clone());
            let origin = self.origin(&room);
            let legacy = file_key(
                origin,
                entry.sender.as_deref(),
                entry.time_raw.as_deref(),
                &entry.name,
                &entry.size_label,
            );
            let day = time.to_zoned_datetime(self.zone()).date();
            // Every legacy row counts, even without an expiry. Only live
            // stable entries get their own separate ordinal.
            let legacy_count = legacy_counts.entry((day, legacy.clone())).or_default();
            *legacy_count += 1;
            let mut legacy_ordinal = *legacy_count;
            let Some(expiry) = entry.expiry.as_deref() else {
                continue;
            };
            if !Date::strptime("%Y-%m-%d", expiry).is_ok_and(|date| date >= today) {
                continue;
            }
            let base = stable_key(origin, &entry.name, &entry.size_label, expiry);
            let count = nights.entry((day, base.clone())).or_default();
            *count += 1;
            let mut ordinal = *count;
            if let Some(keys) = self.rings.get(&room) {
                let prefix = format!("{legacy}#");
                if !keys.contains(&legacy) {
                    let mut ordinals: Vec<u32> = keys
                        .iter()
                        .filter_map(|k| k.strip_prefix(&prefix)?.parse().ok())
                        .collect();
                    if !ordinals.is_empty() {
                        ordinals.sort_unstable();
                        let Some(n) = ordinals.get(ordinal as usize - 1) else {
                            continue;
                        };
                        ordinal = *n;
                        legacy_ordinal = *n;
                    }
                }
            }
            let alias = numbered(base, ordinal);
            self.record(&room, &alias);
            self.stable_owners
                .entry(room)
                .or_default()
                .entry(alias)
                .or_insert_with(|| numbered(legacy, legacy_ordinal));
        }
        Ok(())
    }

    fn settle(&mut self, room: &str, key: &str, stable: Option<&str>) {
        let pending = self.pending_aliases.remove(key);
        if let Some(alias) = pending.as_deref().or(stable) {
            self.record(room, alias);
            self.stable_owners
                .entry(room.to_owned())
                .or_default()
                .insert(alias.to_owned(), key.to_owned());
        }
        self.remove_pending(room, key);
        self.record(room, key);
    }

    /// Whether nothing more is owed for any file key of `room`, the
    /// one question both the skip decision and a room's last-read date ask.
    /// Legacy and stable keys identify a single press. Both move together
    /// on settlement, and dropping the press frees both for a retry.
    /// A key of one room moves through these states (code in this file):
    ///
    /// | state | how it gets there | terminal | opening the room again |
    /// |---|---|---|---|
    /// | not seen | listed, not in the ring or pending | no | presses `Save` |
    /// | pending | `Save` pressed, file not landed (`add_pending`) | no | nothing: `contains` skips the row; reconcile (every cycle, room opened or not) promotes or drops it |
    /// | pending, awaiting a confirmation | press opened a dialog | no | nothing: the pass gives the room no file input; reconcile promotes it or, after 3 days, declines it |
    /// | pending, press result unknown | press cut off at its bound | no | nothing; reconcile promotes it once the file lands, never ages it out |
    /// | captured | landed or promoted with a manifest line, or adopted (`record`) | yes | nothing (only an eviction from the bounded ring offers it again, a duplicate, not a loss) |
    /// | declined | awaiting entry aged out (`record` without a manifest line) | yes | nothing: never offered again; the operator saves it by hand |
    /// | dropped | pending entry too old or past expiry (`remove_pending` only) | no | presses `Save` again while the row is loaded and not expired, so the room is marked in `dropped` until a pass of it runs to its end |
    /// | expired, too big | listed past its expiry or over `max_mb` | yes | skipped again (`skipped`) |
    /// | failed, capped, stopped | press or manifest failed, per-cycle cap, pause or budget | no | presses again; the pass is not complete |
    ///
    /// The room is settled when it has no pending entry of any kind and is
    /// not marked `dropped`.
    pub fn room_settled(&self, room: &str) -> bool {
        self.read_error.is_none()
            && self.pending_for(room).is_empty()
            && !self.dropped.contains(room)
    }

    /// Presses in this room whose file has not landed yet.
    pub fn pending_for(&self, room: &str) -> &[PendingFile] {
        self.pending.get(room).map_or(&[], Vec::as_slice)
    }

    /// Whether any room has a confirmation or an uncertain timed-out press:
    /// the chats-tab guard then closes no stray window.
    pub fn has_awaiting(&self) -> bool {
        self.read_error.is_some()
            || self
                .pending
                .values()
                .flatten()
                .any(|entry| entry.awaiting.is_some())
    }

    /// File names of this room's presses waiting on a confirmation dialog.
    pub fn awaiting_in(&self, room: &str) -> Vec<&str> {
        self.pending_for(room)
            .iter()
            .filter(|entry| entry.awaiting.is_some())
            .map(|entry| entry.name.as_str())
            .collect()
    }

    /// Every protected confirmation or uncertain pending press, oldest
    /// first, as `/api/status` lists them.
    pub fn awaiting_confirmation(&self) -> Vec<state::AwaitingFile> {
        let mut out: Vec<state::AwaitingFile> = self
            .pending
            .iter()
            .flat_map(|(room, entries)| {
                entries
                    .iter()
                    .filter(|entry| entry.awaiting.is_some())
                    .map(move |entry| state::AwaitingFile {
                        room: room.clone(),
                        name: entry.name.clone(),
                        pressed_at: entry.pressed_at.clone(),
                        awaiting: entry.awaiting.clone().unwrap_or_default(),
                    })
            })
            .collect();
        out.sort_by(|a, b| (&a.pressed_at, &a.room).cmp(&(&b.pressed_at, &b.room)));
        out
    }

    pub fn add_pending(&mut self, room: &str, entry: PendingFile) {
        if self.pending_for(room).iter().any(|p| p.key == entry.key) {
            return;
        }
        if let Some(expiry) = &entry.expiry {
            if !self.pending_aliases.contains_key(&entry.key) {
                let base = stable_key(self.origin(room), &entry.name, &entry.size_label, expiry);
                let mut ordinal = entry
                    .key
                    .split_once('#')
                    .and_then(|(_, n)| n.parse().ok())
                    .unwrap_or(1);
                while self.contains(room, &numbered(base.clone(), ordinal)) {
                    ordinal = ordinal.checked_add(1).unwrap_or(1);
                }
                self.pending_aliases
                    .insert(entry.key.clone(), numbered(base, ordinal));
            }
        }
        self.pending
            .entry(room.to_string())
            .or_default()
            .push(entry);
    }

    pub fn remove_pending(&mut self, room: &str, key: &str) {
        self.pending_aliases.remove(key);
        if let Some(list) = self.pending.get_mut(room) {
            list.retain(|entry| entry.key != key);
        }
    }

    pub fn record(&mut self, room: &str, key: &str) {
        let rings = if key.starts_with("v2:") {
            &mut self.stable
        } else {
            &mut self.rings
        };
        let ring = rings.entry(room.to_string()).or_default();
        if ring.iter().any(|k| k == key) {
            return;
        }
        ring.push_front(key.to_string());
        if ring.len() > FILE_RING_CAPACITY {
            let evicted = ring.pop_back().expect("over capacity");
            if let Some(owners) = self.stable_owners.get_mut(room) {
                owners.remove(&evicted);
            }
        }
    }

    pub fn ring_len(&self, room: &str) -> usize {
        self.rings.get(room).map_or(0, VecDeque::len)
    }

    /// True once `path` has already been adopted, promoted, or quick-arrived
    /// onto the manifest — refuse to claim it again for a different
    /// attachment.
    pub fn path_claimed(&self, path: &Path) -> bool {
        let name = path.display().to_string();
        self.claimed_paths.contains(&name)
            && match file_identity(path) {
                Ok(current) => self
                    .claimed_files
                    .get(&name)
                    .is_none_or(|old| *old == current),
                Err(err) => err.kind() != std::io::ErrorKind::NotFound,
            }
    }

    /// Record `path` as claimed. Call this on every adoption, promotion, and
    /// quick arrival so the same physical file is never attributed twice.
    pub fn claim_path(&mut self, path: &Path) {
        let name = path.display().to_string();
        self.claimed_paths.insert(name.clone());
        if let Ok(identity) = file_identity(path) {
            self.claimed_files.insert(name, identity);
        } else {
            self.claimed_files.remove(&name);
        }
    }

    /// A pass-local exclusion set primed with every path already claimed, so
    /// a fresh capture or reconcile pass never re-adopts or re-promotes a
    /// file that already has a manifest line.
    pub fn claimed_paths_seed(&self) -> HashSet<PathBuf> {
        self.claimed_paths
            .iter()
            .map(PathBuf::from)
            .filter(|path| self.path_claimed(path))
            .collect()
    }
}

/// The local ring stores an opaque fingerprint only. No file identity
/// fields are added to the synced manifest.
fn file_identity(path: &Path) -> std::io::Result<String> {
    Ok(identity_from_stat(&rustix::fs::lstat(path)?))
}

fn identity_from_stat(meta: &rustix::fs::Stat) -> String {
    let mut hash = Sha256::new();
    // A remount can change st_dev without changing the file.
    hash.update(meta.st_ino.to_le_bytes());
    hash.update(meta.st_size.to_le_bytes());
    hash.update(meta.st_mtime.to_le_bytes());
    hash.update(meta.st_mtime_nsec.to_le_bytes());
    format!("{:x}", hash.finalize())
}

/// Readers must never quarantine a corrupt snapshot or inspect download
/// paths. Only the writer loads the full ring and performs recovery.
fn pending_snapshot(state_dir: &Path) -> Result<FileRing, String> {
    let input = match crate::atomic_file::open_regular(&state_dir.join("files.json")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(FileRing::default()),
        Err(err) => {
            return Err(format!(
                "cannot read files.json: {err}; check state folder permissions"
            ))
        }
    };
    let mut snapshot: FileRingFile = serde_json::from_reader(std::io::BufReader::new(input))
        .map_err(|err| format!("files.json in the state folder is not usable: {err}; check access and file contents"))?;
    for entry in snapshot.pending.values_mut().flatten() {
        entry.name = entry.name.nfc().collect();
    }
    Ok(FileRing {
        pending: snapshot.pending,
        ..FileRing::default()
    })
}

pub fn pending_confirmations(state_dir: &Path) -> Result<Vec<state::AwaitingFile>, String> {
    Ok(pending_snapshot(state_dir)?.awaiting_confirmation())
}

/// A guard outside the poll cycle must leave unknown confirmations alone.
pub fn any_awaiting(state_dir: &Path) -> bool {
    pending_snapshot(state_dir).map_or(true, |ring| ring.has_awaiting())
}

// ---------------------------------------------------------------------------
// Manifest

fn capture_time(ring: &FileRing) -> String {
    ring.now().strftime("%Y-%m-%dT%H:%M:%S%.9f%:z").to_string()
}

/// One captured file, one JSON line in `media/captured.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Captured {
    pub schema: String,
    pub chat: String,
    pub room_slug: String,
    pub sender: Option<String>,
    pub name: String,
    pub size_label: String,
    pub size_bytes: Option<u64>,
    /// `YYYY-MM-DD`.
    pub expiry: Option<String>,
    pub time_raw: Option<String>,
    pub saved_path: String,
    pub captured_at: String,
    /// True when the file was adopted from the download folder by name and
    /// size without a Save press, so the attribution is inferred.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adopted: bool,
    /// `id` of the envelope whose message carried this file; omitted
    /// when there was not exactly one matching candidate (see
    /// [`MessageIndex`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// A later link updates the original capture in place in this view. Its
/// first position still determines capture order, even after path reuse.
pub(crate) fn current_captures(reader: impl std::io::BufRead) -> std::io::Result<Vec<Captured>> {
    read_captures(reader, |entry, _| entry)
}

// A late link needs the source line, including fields unknown to this reader.
fn read_captures<T>(
    reader: impl std::io::BufRead,
    keep: impl Fn(Captured, usize) -> T,
) -> std::io::Result<Vec<T>> {
    let mut captures = Vec::new();
    let mut positions = HashMap::new();
    for (number, line) in reader.split(b'\n').enumerate() {
        let Ok(entry) = serde_json::from_slice::<Captured>(&line?) else {
            continue;
        };
        if entry.schema != MANIFEST_SCHEMA {
            continue;
        }
        // Legacy captures without a room slug cannot receive later links
        // and can have identical paths and second-resolution timestamps.
        if !entry.room_slug.is_empty() {
            let key = (entry.saved_path.clone(), entry.captured_at.clone());
            let index = *positions.entry(key).or_insert(captures.len());
            if let Some(current) = captures.get_mut(index) {
                *current = keep(entry, number);
                continue;
            }
        }
        captures.push(keep(entry, number));
    }
    Ok(captures)
}

/// One row of the dashboard's Files panel. It names no path: the page
/// never needs one, so none leaves the relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileView {
    pub room: String,
    pub sender: Option<String>,
    pub name: String,
    /// `captured`, `awaiting` (an unanswered dialog), `unknown` (a press
    /// without an answer) or `downloading`.
    pub state: &'static str,
    /// When it was captured or pressed.
    pub at: String,
    pub linked: bool,
}

fn manifest_error(verb: &str, err: &std::io::Error) -> String {
    format!("cannot {verb} the capture manifest: {err}; make sure media/ under the sync root is readable, writable and has free space")
}

/// The files that have not arrived, then the newest captures, `limit` rows
/// in all, each newest first. A manifest line that does not parse is skipped.
/// A `files.json` that is not usable is an error: the empty ring it loads as
/// would hide the files that have not arrived.
pub fn recent_files(
    sync_root: &Path,
    state_dir: &Path,
    limit: usize,
) -> Result<Vec<FileView>, String> {
    let mut rows: Vec<FileView> = pending_snapshot(state_dir)?
        .pending
        .into_iter()
        .flat_map(|(room, entries)| {
            entries.into_iter().map(move |entry| FileView {
                room: room.clone(),
                sender: entry.sender,
                name: entry.name,
                state: match entry.awaiting.as_deref() {
                    None => "downloading",
                    Some(AWAITING_PRESS_UNKNOWN) => "unknown",
                    Some(_) => "awaiting",
                },
                at: entry.pressed_at,
                linked: entry.message_id.is_some(),
            })
        })
        .collect();
    rows.sort_by(|a, b| b.at.cmp(&a.at));
    rows.truncate(limit);
    let room_left = limit - rows.len();
    let file = match fs::File::open(sync_root.join("media/captured.jsonl")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(rows),
        Err(err) => return Err(manifest_error("open", &err)),
    };
    let captures = current_captures(std::io::BufReader::new(file))
        .map_err(|err| manifest_error("read", &err))?;
    rows.extend(
        captures
            .into_iter()
            .rev()
            .take(room_left)
            .map(|entry| FileView {
                room: entry.chat,
                sender: entry.sender,
                name: entry.name,
                state: "captured",
                at: entry.captured_at,
                linked: entry.message_id.is_some(),
            }),
    );
    Ok(rows)
}

/// File messages indexed by NFC filename and canonical clock. Keep the
/// envelope id and whether it is on the bus for every message that carried
/// a file by that name. The poller adds every such message, flagging whether
/// its envelope is on the bus: written in this pass, or skipped by the dedupe
/// ring or high-water mark with a dated or legacy envelope on disk (a file is
/// often saved a cycle after its message was filed). A message with no
/// envelope still counts as a candidate, so it can make a tie but never be
/// the link target.
#[derive(Debug, Default)]
pub struct MessageIndex(HashMap<String, FileTimes>);

type FileTimes = HashMap<String, Vec<(String, bool)>>;

impl MessageIndex {
    /// Add one row. A repeated name in a single bubble is one candidate,
    /// but distinct rows can resolve to the same legacy id above the window.
    pub(crate) fn add_message(
        &mut self,
        names: &[String],
        message_id: &str,
        time_raw: &str,
        on_bus: bool,
    ) {
        let mut seen = HashSet::new();
        for name in names {
            if seen.insert(name.nfc().collect::<String>()) {
                self.add(name, message_id, time_raw, on_bus);
            }
        }
    }

    /// Add one candidate for a single file name.
    pub fn add(&mut self, name: &str, message_id: &str, time_raw: &str, on_bus: bool) {
        self.0
            .entry(name.nfc().collect())
            .or_default()
            .entry(crate::kakao::canonical_time_key(time_raw))
            .or_default()
            .push((message_id.to_string(), on_bus));
    }

    /// The id of the one message that carried `name`. A row with a parseable
    /// time links only to the one candidate at that `HH:MM`, so a file older
    /// than the read window never takes a newer same-name message's id; a
    /// row with no parseable time links only to a sole candidate. Candidates
    /// are counted over every file message in the read, filed or not; zero
    /// or several left, or a sole one whose envelope is not on the bus, means
    /// no link, never a guess.
    fn link(&self, name: &str, time_raw: Option<&str>) -> Option<String> {
        self.candidate(name, time_raw)
            .filter(|(_, filed)| *filed)
            .map(|(id, _)| id.clone())
    }

    fn candidate(&self, name: &str, time_raw: Option<&str>) -> Option<&(String, bool)> {
        let by_time = self.0.get(&name.nfc().collect::<String>())?;
        let rows = match Self::clock(time_raw) {
            Some(time) => by_time.get(&time)?,
            None if by_time.len() == 1 => by_time.values().next()?,
            None => return None,
        };
        match rows.as_slice() {
            [row] => Some(row),
            _ => None,
        }
    }

    fn clock(raw: Option<&str>) -> Option<String> {
        raw.filter(|t| crate::kakao::parse_time_raw(t).is_some())
            .map(crate::kakao::canonical_time_key)
    }
}

/// Take the exclusive advisory lock that serializes manifest writers: the
/// relay's appends and `repair-senders`' rewrite. The lock lives on a sidecar
/// `media/captured.jsonl.lock` (the manifest itself is replaced by rename, so
/// it cannot carry the lock). Released when the returned file is dropped.
pub fn lock_manifest(sync_root: &Path) -> Result<fs::File, String> {
    let dir = sync_root.join("media");
    crate::atomic_file::create_private_dir_all(&dir)
        .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    let path = dir.join("captured.jsonl.lock");
    let lock = fs::OpenOptions::new()
        .mode(0o600)
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    lock.lock()
        .map_err(|err| format!("cannot lock {}: {err}", path.display()))?;
    Ok(lock)
}

/// Append one line to `<sync_root>/media/captured.jsonl` under the manifest
/// lock, so a concurrent `repair-senders` rewrite cannot drop it. One write
/// per line and no fsync: after a crash, or while a sync client copies the
/// file, the last line may be incomplete, and a crash mid-append can leave
/// a partial tail that the next append joins into one malformed line
/// mid-file; readers must skip any unparseable line. See README.md,
/// "Manifest (`media/captured.jsonl`)" write guarantees.
pub fn append_manifest(sync_root: &Path, entry: &Captured) -> Result<(), String> {
    append_capture(sync_root, entry, None).map(|_| ())
}

/// True only when this cycle added a line. Restoring a lost ring update
/// must not count as news a second time.
fn append_capture(
    sync_root: &Path,
    entry: &Captured,
    capture: Option<(&mut FileRing, &str)>,
) -> Result<bool, String> {
    let _lock = lock_manifest(sync_root)?;
    let path = sync_root.join("media").join("captured.jsonl");
    let mut line = serde_json::to_string(entry)
        .map_err(|err| format!("cannot serialize manifest entry: {err}"))?;
    line.push('\n');
    let write = || {
        let mut file = fs::OpenOptions::new()
            .mode(0o600)
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        file.write_all(line.as_bytes())
            .map_err(|err| format!("cannot append to {}: {err}", path.display()))
    };
    let Some((ring, key)) = capture else {
        return write().map(|()| true);
    };
    let saved = Path::new(&entry.saved_path);
    let identity = file_identity(saved).map_err(|err| {
        format!("cannot identify downloaded file: {err}. Check the download and retry.")
    })?;
    let slot = receipt_hash(&entry.saved_path);
    let request = receipt_hash(key);
    let (last, reused) = latest_capture(&path, &entry.saved_path)?;
    let receipts = ring.receipts.entry(slot).or_default();
    // Keep the last committed receipt until its successor actually appears
    // in the manifest. An interrupted append cannot authorize settlement.
    receipts.retain(|r| {
        last.as_ref()
            .is_some_and(|old| old.captured_at == r.captured_at)
    });
    let mut added = true;
    if let Some(old) = last {
        let unclear = "cannot distinguish a replacement from a retry. Check the saved file and capture manifest before retrying.";
        if let Some(receipt) = receipts.last() {
            if receipt.identity == identity {
                if receipt.request != request
                    || (old.chat != entry.chat
                        && (entry.room_slug.is_empty() || old.room_slug != entry.room_slug))
                {
                    return Err(unclear.into());
                }
                added = false;
            }
        } else {
            // Legacy lines have no receipt. A known different claim or a
            // file strictly newer than the old line proves a replacement.
            let changed = ring
                .claimed_files
                .get(&entry.saved_path)
                .is_some_and(|old| *old != identity);
            let newer = state::parse_rfc3339(&old.captured_at)
                .and_then(|at| SystemTime::try_from(at).ok())
                .is_some_and(|when| {
                    let precision = if old.captured_at.contains('.') {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(1)
                    };
                    saved
                        .metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|mtime| mtime > when + precision)
                });
            // With several lines an old claim may refer to an earlier
            // occupant. Without its receipt it cannot identify the last one.
            if !newer && (!changed || reused) {
                return Err(unclear.into());
            }
        }
        if added && old.captured_at == entry.captured_at {
            return Err(unclear.into());
        }
    }
    if added {
        receipts.push(FileReceipt {
            captured_at: entry.captured_at.clone(),
            identity: identity.clone(),
            request,
        });
        if let Some(dir) = &ring.state_dir {
            save_receipts(dir, &ring.receipts)?;
        }
        write()?;
    }
    // Claim the identity checked for this append, even if the path has
    // already been reused by the time the ring is persisted.
    ring.claimed_paths.insert(entry.saved_path.clone());
    ring.claimed_files
        .insert(entry.saved_path.clone(), identity);
    Ok(added)
}

fn latest_capture(path: &Path, saved_path: &str) -> Result<(Option<Captured>, bool), String> {
    let file = match crate::atomic_file::open_regular(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((None, false)),
        Err(err) => {
            return Err(format!(
                "cannot check prior capture: {err}. Check bus access."
            ))
        }
    };
    let mut matches = current_captures(std::io::BufReader::new(file))
        .map_err(|err| format!("cannot check prior capture: {err}. Check bus access."))?
        .into_iter()
        .rev()
        .filter(|entry| entry.saved_path == saved_path);
    Ok((matches.next(), matches.next().is_some()))
}

// ---------------------------------------------------------------------------
// Download verification

/// Regular files currently in `dir`, to be passed to `wait_for_download` as
/// the "already there" set.
pub fn dir_snapshot(dir: &Path) -> Result<HashSet<PathBuf>, String> {
    let error = |err| download_error(dir, err);
    let mut result = HashSet::new();
    for entry in fs::read_dir(dir).map_err(error)? {
        let entry = entry.map_err(error)?;
        if entry.file_type().map_err(error)?.is_file() {
            result.insert(entry.path());
        }
    }
    Ok(result)
}

fn download_error(dir: &Path, err: std::io::Error) -> String {
    format!(
        "cannot read download folder {}: {err}. Check files.download_dir and folder permissions",
        dir.display()
    )
}

/// True when `candidate` is `name` or KakaoTalk's `<stem> (n).<ext>`
/// duplicate form. Both sides are normalized to Unicode NFC before
/// comparing: macOS writes Korean filenames to disk as NFD while the
/// accessibility tree reports them as NFC, and a byte-wise comparison
/// would never match otherwise (see the README `## Files` note).
fn name_matches(candidate: &str, name: &str) -> bool {
    let candidate: String = candidate.nfc().collect();
    let name: String = name.nfc().collect();
    if candidate == name {
        return true;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (name.as_str(), None),
    };
    let Some(rest) = candidate.strip_prefix(stem) else {
        return false;
    };
    let rest = match ext {
        Some(ext) => match rest.strip_suffix(&format!(".{ext}")) {
            Some(rest) => rest,
            None => return false,
        },
        None => rest,
    };
    let Some(inner) = rest.strip_prefix(" (").and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())
}

fn size_matches(size: u64, expected: Option<u64>) -> bool {
    match expected {
        None => true,
        Some(expected) => {
            let expected = expected as f64;
            (size as f64 - expected).abs() <= expected * SIZE_TOLERANCE
        }
    }
}

/// New, non-empty regular files in `dir` that could be this download, the
/// exact-name match (if any) ahead of any `<stem> (n).<ext>` form.
fn download_candidates(
    dir: &Path,
    name: &str,
    expected: Option<u64>,
    before: &HashSet<PathBuf>,
    eligible: impl Fn(&str, u64, SystemTime) -> bool,
) -> Result<Vec<(PathBuf, u64)>, String> {
    let error = |err| download_error(dir, err);
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(error)? {
        let path = entry.map_err(error)?.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if before.contains(&path) || !name_matches(file_name, name) {
            continue;
        }
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(error(err)),
        };
        let size = meta.len();
        if meta.is_file()
            && size > 0
            && size_matches(size, expected)
            && eligible(file_name, size, meta.modified().map_err(error)?)
        {
            let not_exact = file_name.nfc().ne(name.nfc());
            found.push((not_exact, path, size));
        }
    }
    found.sort();
    Ok(found
        .into_iter()
        .map(|(_, path, size)| (path, size))
        .collect())
}

/// Poll `dir` for the file a `Save` press should produce: a new regular file
/// named `name` (or `<stem> (n).<ext>`), sized within 5 % of `expected` when
/// the label gave one, and unchanged across two polls so a half-written file
/// is never reported.
pub fn wait_for_download(
    dir: &Path,
    name: &str,
    expected: Option<u64>,
    before: &HashSet<PathBuf>,
    timeout: Duration,
) -> Result<Option<PathBuf>, String> {
    wait_for_candidates(timeout, || {
        download_candidates(dir, name, expected, before, |_, _, _| true)
    })
}

fn wait_for_candidates(
    timeout: Duration,
    candidates: impl Fn() -> Result<Vec<(PathBuf, u64)>, String>,
) -> Result<Option<PathBuf>, String> {
    let deadline = Instant::now() + timeout;
    let mut seen: HashMap<PathBuf, u64> = HashMap::new();
    loop {
        for (path, size) in candidates()? {
            if seen.get(&path) == Some(&size) {
                return Ok(Some(path));
            }
            seen.insert(path, size);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(DOWNLOAD_POLL);
    }
}

/// The file `name` names, if it is already in `dir` (outside `claimed`) and
/// its size has settled across two polls. This is the no-press lookup: a
/// file saved by hand, or one queued behind a big download and landed since,
/// is a capture, not something to press `Save` for again.
///
/// Filter by the press time or the adoption cutoff on every poll. Only
/// eligible files compete for the exact name ahead of numbered copies.
fn settled_file(
    dir: &Path,
    name: &str,
    expected: Option<u64>,
    claimed: &HashSet<PathBuf>,
    eligible: impl Fn(&str, u64, SystemTime) -> bool,
) -> Result<Option<PathBuf>, String> {
    let candidates = || download_candidates(dir, name, expected, claimed, &eligible);
    if candidates()?.is_empty() {
        return Ok(None);
    }
    wait_for_candidates(DOWNLOAD_POLL, candidates)
}

/// A pending press owns an arrival before an unrelated row can adopt it.
/// Compare all compatible presses, not just the current room. A file in a
/// room folder can belong only to that folder's slug.
fn pending_owner<'a>(
    ring: &'a FileRing,
    slug: Option<&str>,
    name: &str,
    size: u64,
    modified: SystemTime,
) -> Option<(&'a str, &'a str)> {
    ring.pending
        .iter()
        .flat_map(|(room, entries)| {
            entries.iter().filter_map(move |entry| {
                if slug.is_some_and(|s| s != entry.slug)
                    || !name_matches(name, &entry.name)
                    || !size_matches(size, entry.size_bytes)
                {
                    return None;
                }
                let pressed = state::parse_rfc3339(&entry.pressed_at)?;
                let start = SystemTime::try_from(pressed).ok()?;
                let cutoff = if entry.pressed_at_is_start {
                    start
                } else {
                    start.checked_sub(LEGACY_PRESS_WINDOW)?
                };
                let delta = entry
                    .size_bytes
                    .map_or(u64::MAX, |expected| size.abs_diff(expected));
                (modified >= cutoff).then_some((delta, pressed, entry.key.as_str(), room.as_str()))
            })
        })
        .min()
        .map(|(_, _, key, room)| (room, key))
}

/// Manual adoption requires a known size, a recent download and no pending
/// owner. A missing future room folder is normal before the first move.
fn adopt_existing_file(
    dir: &Path,
    name: &str,
    size_bytes: Option<u64>,
    claimed: &HashSet<PathBuf>,
    ring: &FileRing,
    slug: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(expected) = size_bytes else {
        return Ok(None);
    };
    let cutoff = SystemTime::now() - Duration::from_secs(ADOPT_MAX_AGE_DAYS * 24 * 60 * 60);
    settled_file(
        dir,
        name,
        Some(expected),
        claimed,
        |name, size, modified| {
            modified >= cutoff && pending_owner(ring, slug, name, size, modified).is_none()
        },
    )
}

// KakaoTalk creates these files in a different process, outside our umask.
// Leave pre-existing files adopted without a Save press alone.
fn protect_download(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let file = crate::atomic_file::open_regular(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.mode() & 0o077 != 0 {
        if meta.nlink() != 1 {
            return Err("cannot restrict a shared hard link".into());
        }
        file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o600))
            .map_err(|e| format!("cannot restrict download permissions: {e}"))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Downloads<'a> {
    root: &'a Path,
    room_folders: bool,
}

impl Downloads<'_> {
    fn room_dir(&self, slug: &str) -> Result<Option<PathBuf>, String> {
        // A previous move may still need its manifest line after rollback.
        // In flat mode only inspect existing, safe room directories.
        if !crate::rooms::valid_slug(slug) {
            if !self.room_folders {
                return Ok(None);
            }
            return Err("unsafe room slug; check the managed room registry".into());
        }
        let dir = self.root.join(slug);
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) if !self.room_folders => return Ok(None),
            Ok(_) => {
                return Err(
                    "room folder is a symlink or non-directory; replace it with a local directory"
                        .into(),
                )
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(self.room_folders.then_some(dir));
            }
            Err(err) => {
                return Err(format!(
                    "cannot inspect room folder: {err}; check download permissions"
                ))
            }
        }
        Ok(Some(dir))
    }

    fn existing_room_dir(&self, slug: &str) -> Result<Option<PathBuf>, String> {
        let Some(dir) = self.room_dir(slug)? else {
            return Ok(None);
        };
        if dir.try_exists().map_err(|err| download_error(&dir, err))? {
            Ok(Some(dir))
        } else {
            Ok(None)
        }
    }

    fn place(
        &self,
        slug: &str,
        source: &Path,
        name: &str,
        claimed: &HashSet<PathBuf>,
    ) -> Result<PathBuf, String> {
        use std::os::unix::fs::MetadataExt;

        if !self.room_folders {
            return Ok(source.to_owned());
        }
        let Some(dir) = self.room_dir(slug)? else {
            return Ok(source.to_owned());
        };
        let failure = |err| {
            format!("cannot place download: {err}; check room folder permissions and same-volume hard link support")
        };
        let original = source.symlink_metadata().map_err(failure)?;
        if !original.is_file() || Path::new(name).file_name() != Some(name.as_ref()) {
            return Err(
                "invalid download name or nonregular file; check the download folder".into(),
            );
        }
        if source.parent() == Some(dir.as_path()) {
            return Ok(source.to_owned());
        }
        if source.parent() != Some(self.root) {
            return Err("download outside configured root; check files.download_dir".into());
        }
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => (),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(failure(err)),
        }
        self.room_dir(slug)?;
        let (stem, ext) = name
            .rsplit_once('.')
            .map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
        let same =
            |meta: &fs::Metadata| meta.dev() == original.dev() && meta.ino() == original.ino();
        for n in 0u32.. {
            let target = if n == 0 {
                dir.join(name)
            } else {
                dir.join(format!("{stem} ({n}){ext}"))
            };
            if claimed.contains(&target) {
                continue;
            }
            // Linking is exclusive and fails across devices. After an interrupted
            // move both paths may already name the very same regular file.
            match fs::hard_link(source, &target) {
                Ok(()) => (),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !same(&target.symlink_metadata().map_err(failure)?) {
                        continue;
                    }
                }
                Err(err) => return Err(failure(err)),
            }
            self.room_dir(slug)?;
            if !same(&source.symlink_metadata().map_err(failure)?)
                || !same(&target.symlink_metadata().map_err(failure)?)
            {
                return Err(
                    "download changed during placement; inspect both paths before retrying".into(),
                );
            }
            fs::remove_file(source).map_err(failure)?;
            return Ok(target);
        }
        Err("no free destination name; check the room folder".into())
    }
}

// ---------------------------------------------------------------------------
// Room UI

/// The window operations one capture pass needs.
pub trait RoomFileUi {
    /// Bring the newest messages into view before the listing.
    fn scroll_to_bottom(&self, room: &str) -> Result<(), String>;
    /// Every transcript row KakaoTalk has loaded, with its content, whatever
    /// the scroll position.
    fn list_rows(&self, room: &str) -> Result<Vec<RowSnapshot>, String>;
    /// The same listing, optionally collecting fixed UI labels for the
    /// pass diagnostic. No extra driver call or change to press targets.
    fn list_with_labels(
        &self,
        room: &str,
        _labels: &mut BTreeSet<&'static str>,
    ) -> Result<Vec<RowSnapshot>, String> {
        self.list_rows(room)
    }
    /// What showed right after the press; empty when nothing did.
    fn press_save(&self, room: &str, file: &FileRow) -> Result<PressReply, String>;
    /// Leaving room windows open is what corrupts later scans, so closing is
    /// not optional.
    fn close_window(&self, room: &str) -> Result<(), String>;
}

/// Raise the window titled exactly `room`, then press End.
const SCROLL_SCRIPT: &str = r#"tell application "System Events" to tell process "KakaoTalk"
  set w to first window whose title is "{{ROOM}}"
  perform action "AXRaise" of w
  set frontmost to true
  key code 119
end tell"#;

/// One line per row: `<index>\t<0|1 has Save>\t<static texts joined by US>`.
/// Rows nest inside rows (a file bubble is an outer row plus an inner row
/// that owns the buttons and can repeat the same texts), so `relayRows`
/// walks every nesting depth to list them all, but `relayHasSave` and
/// `relayTexts` stop at a nested row's boundary so its Save button and
/// texts are credited only to that inner row, not to its parent too; the
/// index is the position in the flattened row list.
const LIST_ROWS_SCRIPT: &str = r#"on relayRows(el, depth)
  set acc to {}
  if depth > 6 then return acc
  tell application "System Events"
    try
      repeat with r in (every row of el)
        set end of acc to (contents of r)
        set acc to acc & (my relayRows(r, depth + 1))
      end repeat
    end try
  end tell
  return acc
end relayRows

on relayHasSave(el, depth)
  if depth > 6 then return false
  tell application "System Events"
    try
      repeat with b in (every button of el)
        try
          if (name of b) is "Save" then return true
        end try
      end repeat
    end try
    try
      repeat with c in (every UI element of el)
        -- A nested row is its own row, enumerated separately by
        -- relayRows; do not credit its Save button to this row too.
        set isRow to false
        try
          if (class of c) is row then set isRow to true
        end try
        if not isRow then
          if my relayHasSave(c, depth + 1) then return true
        end if
      end repeat
    end try
  end tell
  return false
end relayHasSave

on relayTexts(el, depth)
  set acc to {}
  if depth > 6 then return acc
  tell application "System Events"
    try
      repeat with t in (every static text of el)
        try
          set v to (value of t)
          if v is not missing value then set end of acc to (v as text)
        end try
      end repeat
    end try
    try
      repeat with c in (every UI element of el)
        -- Same boundary as relayHasSave: a nested row's texts belong to
        -- that row, not to this one.
        set isRow to false
        try
          if (class of c) is row then set isRow to true
        end try
        if not isRow then
          set acc to acc & (my relayTexts(c, depth + 1))
        end if
      end repeat
    end try
  end tell
  return acc
end relayTexts

set unitSep to (character id 31)
set rowList to {}
tell application "System Events" to tell process "KakaoTalk"
  set w to first window whose title is "{{ROOM}}"
  repeat with sa in (every scroll area of w)
    repeat with tb in (every table of sa)
      set rowList to rowList & (my relayRows(tb, 0))
    end repeat
  end repeat
end tell
set out to {}
set idx to 0
repeat with r in rowList
  set flag to "0"
  if my relayHasSave(r, 0) then set flag to "1"
  set rowText to my relayTexts(r, 0)
  set AppleScript's text item delimiters to unitSep
  set joined to (rowText as text)
  set AppleScript's text item delimiters to ""
  set end of out to ((idx as text) & tab & flag & tab & joined)
  set idx to idx + 1
end repeat
set AppleScript's text item delimiters to (character id 10)
set outText to (out as text)
set AppleScript's text item delimiters to ""
return outText"#;

/// Quote a room title for interpolation into an AppleScript string literal.
fn escape_applescript(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `<index>\t<flag>\t<texts>` lines back into snapshots. Malformed lines are
/// dropped rather than failing the whole pass.
fn parse_row_lines(raw: &str) -> Vec<RowSnapshot> {
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let index: u32 = parts.next()?.trim().parse().ok()?;
            let has_save = parts.next()?.trim() == "1";
            let texts = parts.next().unwrap_or_default();
            Some(RowSnapshot {
                index,
                native_sender: None,
                save_error: None,
                texts: texts
                    .split('\u{1f}')
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
                    .collect(),
                has_save,
            })
        })
        .collect()
}

/// Legacy row inspection only. System Events cannot detect Save dialogs,
/// so it must never press Save or close a room window.
pub struct SystemEventsUi<'a> {
    pub runner: &'a dyn crate::kakao_window::ScriptRunner,
}

impl SystemEventsUi<'_> {
    fn run(&self, template: &str, room: &str) -> Result<String, String> {
        self.runner
            .run_osascript(&template.replace("{{ROOM}}", &escape_applescript(room)))
    }
}

impl RoomFileUi for SystemEventsUi<'_> {
    fn scroll_to_bottom(&self, room: &str) -> Result<(), String> {
        self.run(SCROLL_SCRIPT, room).map(|_| ())
    }

    fn list_rows(&self, room: &str) -> Result<Vec<RowSnapshot>, String> {
        self.run(LIST_ROWS_SCRIPT, room)
            .map(|raw| parse_row_lines(&raw))
    }

    fn press_save(&self, _room: &str, _file: &FileRow) -> Result<PressReply, String> {
        Err("System Events files backend is disabled: cannot detect Save dialogs".into())
    }

    fn close_window(&self, _room: &str) -> Result<(), String> {
        Err("System Events files backend is disabled: cannot detect Save dialogs".into())
    }
}

/// Native accessibility implementation: one `agent-kakao-driver` process per
/// call.
///
/// `SystemEventsUi` reaches every element through its own Apple event, which
/// measured at over four minutes for a ~40-row table; the
/// driver does the same walk through `AXUIElementCopyAttributeValue` and
/// finishes in seconds. See `helpers/agent-kakao-driver`
/// (`Sources/agent-kakao-driver/main.swift`).
pub struct AxHelperUi {
    pub binary: PathBuf,
    /// `press-save --snapshot-dir`: where the driver saves a redacted
    /// snapshot of a dialog a press opened.
    pub snapshot_dir: Option<PathBuf>,
    /// `press-save --accept-nonfriend-warning` (`files.accept_nonfriend_warning`).
    pub accept_nonfriend_warning: bool,
}

/// Older drivers omit completeness. An exact Save is still checked
/// by the driver at press time.
#[derive(Deserialize)]
struct HelperRow {
    #[serde(default)]
    buttons: serde_json::Value,
    index: u32,
    #[serde(default)]
    texts: Vec<String>,
    #[serde(default)]
    has_save: bool,
    #[serde(default)]
    complete: Option<bool>,
    #[serde(skip)]
    failure_fields: String,
    #[serde(default)]
    items: Option<Vec<crate::native::DumpItem>>,
    #[serde(default)]
    message_index: Option<usize>,
    #[serde(default)]
    frame: Option<crate::native::Frame>,
    #[serde(default)]
    transcript: Option<crate::native::Frame>,
}

fn attachment_metadata(texts: &[String]) -> bool {
    texts
        .iter()
        .any(|text| is_size_text(text) && parse_size(text).is_some())
        && texts.iter().any(|text| is_expiry_text(text))
}

// Only fixed driver vocabulary can reach the log. An invalid diagnostic
// must not discard the row or change its existing Save checks.
fn row_failure_fields(line: &str) -> String {
    #[derive(Deserialize)]
    struct Diagnostic {
        incomplete: serde_json::Value,
    }
    let Ok(Diagnostic {
        incomplete: failure,
    }) = serde_json::from_str(line)
    else {
        return String::new();
    };
    const REASONS: &[&str] = &[
        "request_failed",
        "attribute_failed",
        "missing_role",
        "invalid_children",
        "depth_limit",
        "row_children_request_failed",
        "row_children_attribute_failed",
        "row_children_invalid",
    ];
    const ROLES: &[&str] = &[
        "AXRow",
        "AXCell",
        "AXGroup",
        "AXStaticText",
        "AXTextArea",
        "AXTextField",
        "AXButton",
        "AXLink",
        "AXImage",
        "AXScrollArea",
        "AXScrollBar",
        "AXTable",
        "AXList",
        "AXOutline",
        "AXUnknown",
    ];
    const ATTRIBUTES: &[&str] = &[
        "AXRole",
        "AXValue",
        "AXTitle",
        "AXDescription",
        "AXChildren",
    ];
    const ERRORS: &[&str] = &[
        "invalid element",
        "cannot complete",
        "failure",
        "illegal argument",
        "attribute unsupported",
        "no value",
        "not implemented",
        "api disabled",
        "malformed reply",
        "malformed AX error",
        "other",
    ];
    let mut fields = String::new();
    for (key, allowed) in [
        ("reason", REASONS),
        ("role", ROLES),
        ("attribute", ATTRIBUTES),
        ("error", ERRORS),
    ] {
        if let Some(value) = failure[key].as_str().filter(|s| allowed.contains(s)) {
            fields.push_str(&format!(" {key}={value}"));
        } else if key == "reason" {
            break;
        }
    }
    fields
}

impl HelperRow {
    fn parse(line: &str) -> serde_json::Result<Self> {
        let mut row = serde_json::from_str::<Self>(line)?;
        // Parse the optional diagnostic separately. Even duplicate keys or
        // excessive nesting must leave the original incomplete row intact.
        if row.complete == Some(false) {
            row.failure_fields = row_failure_fields(line);
        }
        Ok(row)
    }

    fn save_error(&self, texts: &[String]) -> Option<RowSaveError> {
        let saves = self
            .buttons
            .as_array()
            .into_iter()
            .flatten()
            .filter(|button| button.as_str() == Some("Save"))
            .count();
        // Older drivers could report has_save=false despite an exact Save.
        let mismatch = saves == 1 && !self.has_save;
        let incomplete = self.complete == Some(false);
        let kind = if saves > 1 {
            "multiple Save buttons"
        } else if incomplete || mismatch {
            "incomplete row"
        } else if self.has_save && texts.iter().all(|text| is_row_noise(text)) {
            "missing filename"
        } else {
            return None;
        };

        let details = if incomplete || mismatch {
            let fields = if incomplete {
                self.failure_fields.as_str()
            } else {
                " reason=save_flag_mismatch"
            };
            let yes_no = |seen| if seen { "yes" } else { "no" };
            format!(
                "{fields} save={} file_details={}",
                yes_no(self.has_save || saves > 0),
                yes_no(attachment_metadata(texts))
            )
        } else {
            String::new()
        };
        Some(RowSaveError { kind, details })
    }
}

/// Helper stdout back into snapshots. A malformed line is dropped rather than
/// failing the whole pass, the same way `parse_row_lines` treats one.
fn parse_helper_rows(raw: &str, labels: &mut BTreeSet<&'static str>) -> Vec<RowSnapshot> {
    let parsed: Vec<_> = raw
        .lines()
        .map(|line| HelperRow::parse(line.trim()))
        .collect();
    // A missing/malformed raw row cannot safely be crossed by look-ahead.
    // Older drivers retain the distance rule without any filename guess.
    let has_geometry = !parsed.is_empty()
        && parsed.iter().all(|row| {
            row.as_ref().is_ok_and(|row| {
                row.items.is_some() && row.transcript.is_some() && row.message_index.is_some()
            })
        });
    let helpers: Vec<_> = parsed.into_iter().filter_map(Result::ok).collect();
    let contexts = if has_geometry {
        let mut seen = HashSet::new();
        let dump = crate::native::ReadDump {
            transcript: helpers.first().and_then(|row| row.transcript),
            rows: helpers
                .iter()
                .filter(|row| seen.insert(row.message_index.unwrap()))
                .map(|row| crate::native::DumpRow {
                    index: row.message_index.unwrap(),
                    frame: row.frame,
                    items: row.items.clone().unwrap_or_default(),
                })
                .collect(),
            ..Default::default()
        };
        crate::native::file_row_context(&dump)
    } else {
        HashMap::new()
    };
    helpers
        .into_iter()
        .map(|row| {
            let mut texts: Vec<_> = row
                .texts
                .iter()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .collect();
            let save_error = row.save_error(&texts);
            if !row.has_save && attachment_metadata(&texts) {
                for button in row.buttons.as_array().into_iter().flatten() {
                    labels.insert(match button.as_str() {
                        Some("Open") => "Open",
                        Some("Show in Finder") => "Show in Finder",
                        Some("Save") => "Save",
                        Some("Save As") => "Save As",
                        Some("저장") => "저장",
                        Some("다른 이름으로 저장") => "다른 이름으로 저장",
                        _ => "unknown",
                    });
                }
            }
            // parse_rows keeps nearest_time; give a native file row its resolved
            // label from this very snapshot so the exact-time message link holds.
            let context = row.message_index.and_then(|index| contexts.get(&index));
            if row.has_save && !texts.iter().any(|text| is_time(text)) {
                if let Some(time) = context.map(|c| &c.time_raw).filter(|time| !time.is_empty()) {
                    texts.push(time.clone());
                }
            }
            RowSnapshot {
                index: row.index,
                native_sender: has_geometry.then(|| {
                    context
                        .map_or(crate::kakao::UNKNOWN_AUTHOR, |c| c.author.as_str())
                        .to_owned()
                }),
                texts,
                has_save: row.has_save,
                save_error,
            }
        })
        .collect()
}

/// The helper's `{"error": "..."}` reply, or whatever it did print.
fn helper_error(stdout: &str, output: &command_output::BoundedOutput) -> String {
    for line in stdout.lines().rev() {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(line.trim()) {
            if let Some(serde_json::Value::String(message)) = map.get("error") {
                return message.clone();
            }
        }
    }
    output
        .diagnostic_tail(400)
        .unwrap_or_else(|| format!("{DRIVER_NAME} exited with {}", output.status))
}

/// Run one driver subcommand and return its stdout, or the `{"error": ...}`
/// it printed. Shared with `kakao::KakaoClient::read_native`: both
/// callers need the same AUTOMATION lock, the same bounded output and the
/// same error surfacing, and the driver is the only thing that runs here.
pub(crate) fn run_driver(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    run_driver_with_input(binary, args, None, timeout)
}

/// The window each room's last `open` named, by driver and room. KakaoTalk can
/// title a room's window differently from its chat-list row, so `open` then
/// answers with the window's number and every later command for the room
/// carries it (`--window`).
static ROOM_WINDOWS: Mutex<BTreeMap<(PathBuf, String), u64>> = Mutex::new(BTreeMap::new());

/// The subcommands that act on the window `open` left for a room. `send` opens
/// the room itself and takes no window.
const WINDOW_COMMANDS: [&str; 8] = [
    "read",
    "rows",
    "scroll-bottom",
    "press-save",
    "download-photo",
    "expand",
    "export-text",
    "close",
];

fn room_windows() -> MutexGuard<'static, BTreeMap<(PathBuf, String), u64>> {
    ROOM_WINDOWS.lock().unwrap_or_else(|err| err.into_inner())
}

/// `run_driver` with text for `send` or a file target for `press-save` on stdin.
/// The one place that runs the driver, so it also keeps `ROOM_WINDOWS`: an
/// `open` that succeeds replaces the room's entry, and no entry means the
/// title is enough. One that fails keeps it: the clean-up `close` after it
/// must not go by a title another room's window can have.
pub(crate) fn run_driver_with_input(
    binary: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, String> {
    let (Some(&command), Some(&room)) = (args.first(), args.get(1)) else {
        return run_driver_command(binary, args, input, timeout);
    };
    let key = (binary.to_path_buf(), room.to_string());
    if command == "open" {
        let reply = run_driver_command(binary, args, input, timeout)?;
        #[derive(Deserialize)]
        struct Opened {
            window: Option<u64>,
        }
        match serde_json::from_str(&reply) {
            Ok(Opened {
                window: Some(window),
            }) => room_windows().insert(key, window),
            _ => room_windows().remove(&key),
        };
        return Ok(reply);
    }
    let window = WINDOW_COMMANDS
        .contains(&command)
        .then(|| room_windows().get(&key).copied())
        .flatten()
        .map(|window| window.to_string());
    let Some(window) = window else {
        return run_driver_command(binary, args, input, timeout);
    };
    let args = [args, &["--window", window.as_str()]].concat();
    run_driver_command(binary, &args, input, timeout)
}

fn run_driver_command(
    binary: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, String> {
    // See crate::kakao::AUTOMATION: the System Events scripts and this
    // driver drive the same KakaoTalk windows.
    let _guard = crate::kakao::AUTOMATION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let subcommand = args.first().copied().unwrap_or_default();
    let mut command = std::process::Command::new(binary);
    command.args(args);
    let output =
        command_output::run_bounded_with_input(&mut command, input, timeout, HELPER_OUTPUT_LIMITS)
            .map_err(|err| format!("{DRIVER_NAME} {subcommand}: {err}"))?;
    if output.termination == command_output::CommandTermination::TimedOut {
        return Err(format!(
            "{DRIVER_NAME} {subcommand}: {DRIVER_TIMEOUT} no reply within {timeout:?}"
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        return Ok(stdout);
    }
    Err(format!(
        "{DRIVER_NAME} {subcommand}: {}",
        helper_error(&stdout, &output)
    ))
}

impl AxHelperUi {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<String, String> {
        run_driver(&self.binary, args, timeout)
    }

    /// `doctor`'s Accessibility probe: run the helper's cheap `check`
    /// subcommand (no KakaoTalk window needed) and report whether macOS has
    /// granted it Accessibility. `timeout` is the caller's own bound, not
    /// this module's `HELPER_TIMEOUT` — `main.rs` gives it 60s so a human
    /// running `doctor` has time to answer the TCC prompt.
    pub fn check_trusted(&self, timeout: Duration) -> Result<bool, String> {
        let raw = self.run(&["check"], timeout)?;
        #[derive(Deserialize)]
        struct CheckReply {
            trusted: bool,
        }
        let reply: CheckReply = serde_json::from_str(raw.trim())
            .map_err(|err| format!("{DRIVER_NAME} check: bad reply {raw:?}: {err}"))?;
        Ok(reply.trusted)
    }
}

impl RoomFileUi for AxHelperUi {
    fn scroll_to_bottom(&self, room: &str) -> Result<(), String> {
        self.run(&["scroll-bottom", room], HELPER_TIMEOUT)
            .map(|_| ())
    }

    fn list_rows(&self, room: &str) -> Result<Vec<RowSnapshot>, String> {
        self.list_with_labels(room, &mut BTreeSet::new())
    }

    fn list_with_labels(
        &self,
        room: &str,
        labels: &mut BTreeSet<&'static str>,
    ) -> Result<Vec<RowSnapshot>, String> {
        self.run(&["rows", room], HELPER_ROWS_TIMEOUT)
            .map(|raw| parse_helper_rows(&raw, labels))
    }

    /// A reply that does not parse still means the press went through:
    /// nothing seen, not a failure, which would press the row again.
    fn press_save(&self, room: &str, file: &FileRow) -> Result<PressReply, String> {
        // A legacy driver requires an integer here and exits before touching
        // KakaoTalk. Never fall back to an unverified press by row number.
        let index = format!("v2:{}", file.index);
        let expected =
            serde_json::json!({"name": file.name, "size_label": file.size_label}).to_string();
        let dir = self
            .snapshot_dir
            .as_ref()
            .map(|dir| dir.display().to_string());
        let mut args = vec!["press-save", room, &index];
        if let Some(dir) = &dir {
            args.extend(["--snapshot-dir", dir.as_str()]);
        }
        if self.accept_nonfriend_warning {
            args.push("--accept-nonfriend-warning");
        }
        let raw = run_driver_with_input(
            &self.binary,
            &args,
            Some(expected.as_bytes()),
            PRESS_SAVE_TIMEOUT,
        )
        .map_err(|error| {
            if error.ends_with("press-save needs a window title and a row index") {
                format!(
                    "{OUTDATED_DRIVER} outdated {DRIVER_NAME}. Update the driver for checked file saves"
                )
            } else if error == format!("{DRIVER_NAME} press-save: {SAVE_ROW_CHANGED}") {
                SAVE_ROW_CHANGED.to_string()
            } else {
                error
            }
        })?;
        Ok(serde_json::from_str(raw.trim()).unwrap_or_default())
    }

    fn close_window(&self, room: &str) -> Result<(), String> {
        self.run(&["close", room], HELPER_TIMEOUT).map(|_| ())
    }
}

/// Which backend a cycle's file pass should drive.
pub enum FileUiBackend {
    /// The native helper found at this path.
    AxHelper(PathBuf),
    /// No safe file UI backend is available; do not drive any file UI.
    Disabled(String),
}

/// Where a driver binary may live: next to the running relay first (that is
/// where `deploy/setup.sh` and the helper's `build.sh` put it), then the
/// install directory.
fn driver_dirs() -> Vec<PathBuf> {
    crate::cli_path::relay_executable()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .into_iter()
        .chain([crate::config::config_dir().join("bin")])
        .collect()
}

/// Only search the supplied directories. Tests can use synthetic drivers
/// here without consulting the machine's PATH.
fn find_driver(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(DRIVER_NAME))
        .find(|path| crate::cli_path::is_executable(path))
}

/// The driver to run: `agent-kakao-driver` next to the relay, in
/// `~/.agent-kakao-relay/bin` or on PATH. An ungranted one is run anyway: its
/// `status` reports the missing grant, and every other command fails with it.
pub fn driver_path() -> Option<PathBuf> {
    // Unit tests inject their own clients and file UIs. Falling back to
    // an installed driver here can close a real window after a fake read.
    if cfg!(test) {
        return None;
    }
    find_driver(&driver_dirs()).or_else(|| crate::cli_path::resolve_program(DRIVER_NAME))
}

/// Resolve `files.helper` to the driver, or disable file UI collection.
/// System Events cannot detect Save dialogs and is never a fallback.
pub fn resolve_ax_helper(cfg: &FilesConfig) -> FileUiBackend {
    resolve_file_backend(cfg, driver_path())
}

fn resolve_file_backend(cfg: &FilesConfig, driver: Option<PathBuf>) -> FileUiBackend {
    let missing = || {
        FileUiBackend::Disabled(format!(
            "files: no {DRIVER_NAME} binary found; file UI collection disabled (no Save presses or window closes); build helpers/{DRIVER_NAME}/build.sh"
        ))
    };
    match cfg.helper.trim().to_ascii_lowercase().as_str() {
        "system-events" => FileUiBackend::Disabled(
            "files: System Events cannot detect Save dialogs; file UI collection disabled (no Save presses or window closes); use files.helper: auto with agent-kakao-driver".into()
        ),
        LEGACY_DRIVER_NAME => {
            warn_legacy_helper_alias_once();
            driver.map_or_else(missing, FileUiBackend::AxHelper)
        }
        "auto" | "" | DRIVER_NAME | crate::kakao::LEGACY_ENGINE_NATIVE => {
            driver.map_or_else(missing, FileUiBackend::AxHelper)
        }
        other => FileUiBackend::Disabled(format!(
            "files.helper {other:?} is not supported; file UI collection disabled (no Save presses or window closes)"
        )),
    }
}

/// A disabled pass says why once per process, rather than once per cycle.
pub(crate) fn log_disabled_backend_once(state_dir: &Path, reason: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| crate::state::log_line(state_dir, reason));
}

/// `files.helper: axhelper` still selects the driver; say so once per
/// process rather than once per cycle. There is no state dir here, so this
/// goes to stderr (launchd's relay log), like the other startup diagnostics.
fn warn_legacy_helper_alias_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        crate::cli_output::warning(&format!(
            "files.helper {LEGACY_DRIVER_NAME:?} is the deprecated name for {DRIVER_NAME:?}; \
             it still selects the driver"
        ));
    });
}

// ---------------------------------------------------------------------------
// One room, one cycle

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureReport {
    /// Evidence for settling offline requests after a complete pass.
    pub(crate) expired_rows: Vec<(String, Option<String>)>,
    pub captured: u32,
    pub failed: u32,
    pub skipped: u32,
    /// `Save` pressed, file not on disk yet: queued behind a bigger download
    /// and left to `reconcile_pending`. Not a failure.
    pub pending: u32,
    /// `scroll_to_bottom` failed or was refused: a failure still lists
    /// the room's rows once, a refusal ends the pass; either way
    /// the transcript may not have been at its bottom.
    pub scroll_failed: bool,
    /// `Save` pressed and a confirmation dialog showed: pending until
    /// the operator answers it. Not a failure, and not in `pending`.
    pub awaiting: u32,
    /// `Save` pressed and the driver accepted the non-friend download
    /// warning it opened: an ordinary press from there on, also counted
    /// in `captured` or `pending`.
    pub confirmed: u32,
    /// The caller must not close the room's windows: a press here
    /// opened a confirmation dialog or the room still awaits one, or
    /// `scroll-bottom` was refused for another reason than an open dialog, or
    /// `press-save` was refused for its window (not exactly one standard
    /// window titled the room), after which closing by title may hit another
    /// window.
    pub keep_windows: bool,
    /// `scroll-bottom` or `press-save` refused because a dialog is open
    /// somewhere. The room has no awaiting entry of its own, so its
    /// windows close as usual (the driver's `close` refuses under its own
    /// sheet).
    pub dialog_refusals: u32,
    /// A pause request stopped the pass before it was done: rows may
    /// be left unhandled, with nothing in `errors`.
    pub stopped: bool,
    /// Rows left for a later cycle by `per_cycle_limit`, also counted
    /// in `skipped`.
    pub capped: u32,
    /// Why capture stopped, for example an unreadable download folder,
    /// file state, receipt file or capture manifest. Also in
    /// `errors`.
    pub deferred: Option<String>,
    /// Why this room saved no file when the ring seeded from the manifest
    /// could not be written to `files.json`.
    pub state_unsaved: Option<String>,
    /// Failures and anything left undone, one line each.
    pub errors: Vec<String>,
    /// Lines about outcomes that succeeded (an adopted file, an accepted
    /// non-friend warning), logged like `errors` but not a failure.
    pub notes: Vec<String>,
}

/// Whether this room's files are all collected after its pass: the
/// pass ran to its end (`CaptureReport::complete`) and the ring owes nothing
/// for the room (`FileRing::room_settled`), a file pending from an earlier
/// cycle or dropped included.
pub fn room_collected(report: &CaptureReport, ring: &FileRing, room: &str) -> bool {
    report.complete() && ring.room_settled(room)
}

impl CaptureReport {
    /// The pass ran to its end and left nothing unhandled: every file
    /// it listed is captured or was already handled, with no pause stop,
    /// nothing left by the per-cycle cap, no failed file, no press still
    /// pending or awaiting a confirmation, no scroll failure and no error.
    pub fn complete(&self) -> bool {
        !self.stopped
            && self.capped == 0
            && self.failed == 0
            && self.pending == 0
            && self.awaiting == 0
            && !self.scroll_failed
            && self.errors.is_empty()
    }
}

#[derive(Default)]
struct PassCounts {
    listed: usize,
    captured: usize,
    expired: usize,
    too_big: usize,
    no_save: usize,
    labels: BTreeSet<&'static str>,
}

impl PassCounts {
    fn listed_files(&mut self, rows: &[RowSnapshot]) -> Vec<FileRow> {
        self.no_save = rows
            .iter()
            .filter(|r| !r.has_save && attachment_metadata(&r.texts))
            .count();
        let files = parse_rows(rows);
        self.listed = files.len();
        files
    }

    fn finish(self, mut report: CaptureReport) -> CaptureReport {
        let mut line = format!(
            "listed={} already={} expired={} too_big={} capped={} no_save={}",
            self.listed, self.captured, self.expired, self.too_big, report.capped, self.no_save
        );
        for label in self.labels {
            line.push_str(" button=");
            line.push_str(label);
        }
        report.notes.push(line);
        report
    }
}

/// Capture the new files of one room: scroll to the bottom, list the loaded
/// transcript rows (relisting only on a confirmed row change), and for every file that is not already captured,
/// not expired, not larger than `max_mb` and within the cycle budget, press
/// `Save`. Failures are counted and reported, never fatal.
///
/// There is no paging: the listing holds every row KakaoTalk has
/// loaded, with its content, whatever the scroll position, and a page-up
/// that loaded older history would relist rows handled here and re-key them
/// `#2` (a second press). History KakaoTalk has not loaded stays out of
/// reach.
///
/// A file already sitting in `download_dir` under this name and size (a
/// manual save, or a download from an earlier cycle that has landed since) is
/// adopted without a press. Otherwise `Save` is pressed and the file is given
/// [`QUICK_ARRIVAL`]; anything slower — KakaoTalk downloads one file at a
/// time, so a small file queued behind a 35 MB one waits minutes — is parked
/// as pending and left to [`reconcile_pending`], which runs once more for
/// this room before the pass returns. A pending key is never pressed again.
///
/// Closing the room window is the caller's job, in one place for every
/// outcome — this function can be reached on paths that never run (a read
/// error, a room-title mismatch) and the window is open on those too.
///
/// With an expiry, also check (room, normalized name, size, expiry)
/// independently of the inferred sender and time. Each key has its own
/// occurrence count. A copy replacing an identical one outside the window
/// cannot be distinguished from the original.
/// Two rows sharing the same (sender, time, name, size) are two separate
/// attachments, not a duplicate: within this pass, the first keeps its
/// plain capture key so existing ring entries stay valid, and every further
/// repeat is numbered `#2`, `#3`, ... in the order encountered. `parse_rows`
/// already drops a `Save`-owning row that is a byte-identical repeat of the
/// row right before it (a nested-row accessibility artifact, not a second
/// file), so a genuinely repeated identical file sent back-to-back is
/// counted once when the two rows land adjacent; a repeat separated by any
/// other row is a real second send and gets numbered here.
///
/// `should_stop` and `deadline` are both polled before the listing and
/// before each `Save` attempt, so a pause request or a spent room budget lands
/// promptly instead of after the whole room is exhausted; the room is
/// captured as far as it got. A room stopped by its `deadline` counts one
/// `skipped` and says so in `errors`.
///
/// Every file that gets a manifest line or a pending entry is linked to the
/// message that carried it through `messages`, this room's entire read (see
/// [`MessageIndex`]); a pending entry carries the link to its promotion.
///
/// A press whose non-friend download warning the driver accepted
/// (`confirmed: true`) is an ordinary press, counted in `confirmed` too. A
/// press that opened any other confirmation dialog, or one not confirmed gone
/// after `OK`, is parked as pending, awaiting the operator, with no download wait,
/// and ends the pass: nothing more is pressed in this room. A room with a
/// press still awaiting an answer gets no file input at all, not even the
/// scroll, until that entry is promoted or ages out. In both cases
/// `keep_windows` tells the caller not to close the room's windows.
///
/// Any `scroll-bottom` refusal ends the pass before the listing: a
/// refusal is final for the room, and `rows` does not repeat its window
/// checks; it keeps the windows too, unless the refusal is about an open
/// dialog. A `press-save` refused for its window ends the pass the same
/// way, counted failed. A scroll or press refused because a dialog is open (somewhere
/// else: this room has no awaiting entry) ends the pass without counting a
/// failure, counts in `dialog_refusals`, and leaves the windows to close as
/// usual. A scroll that merely failed still lists the loaded rows once.
///
/// Presses and settlements persist immediately when the ring has a state directory.
#[allow(clippy::too_many_arguments)]
pub fn capture_room(
    ui: &dyn RoomFileUi,
    ring: &mut FileRing,
    cfg: &FilesConfig,
    room: &str,
    slug: &str,
    sync_root: &Path,
    today: Date,
    messages: &MessageIndex,
    should_stop: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) -> CaptureReport {
    let mut report = CaptureReport::default();
    let mut counts = PassCounts::default();
    if let Some(error) = &ring.read_error {
        report.keep_windows = true;
        report.deferred = Some(error.clone());
        report.errors.push(error.clone());
        return counts.finish(report);
    }
    let awaiting = ring.awaiting_in(room);
    if !awaiting.is_empty() {
        report.keep_windows = true;
        report.errors.push(format!(
            "{room}: Save for {} is awaiting a confirmation dialog; no file input in this room \
             until it lands or ages out",
            awaiting
                .iter()
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        return counts.finish(report);
    }
    let seed = ring.seed(sync_root, today);
    if let Err(err) = &seed {
        report.errors.push(err.clone());
        // `seed` can also fail after it has read the manifest, on saving the
        // ring; the next room then goes on with the seeded ring.
        let cause = if ring.seeded {
            &mut report.state_unsaved
        } else {
            &mut report.deferred
        };
        *cause = Some(err.clone());
    }
    match cfg.download_dir_path() {
        None => report
            .errors
            .push(format!("files.download_dir is not set; {room} skipped")),
        Some(download_dir) => {
            // The folder may have become inaccessible since cycle preflight.
            // Reopen it before scrolling without scanning every entry again.
            if let Err(err) = fs::read_dir(&download_dir) {
                let error = download_error(&download_dir, err);
                report.deferred = Some(error.clone());
                report.errors.push(error);
                return counts.finish(report);
            }
            let mut scroll_refused = false;
            if let Err(err) = ui.scroll_to_bottom(room) {
                report.scroll_failed = true;
                // A driver refusal is final for the room: no listing, no press,
                // and no close unless it is about a dialog elsewhere.
                scroll_refused = err.contains("[REFUSED]");
                if err.contains(DIALOG_OPEN) {
                    report.dialog_refusals += 1;
                } else {
                    report.keep_windows = scroll_refused;
                }
                report
                    .errors
                    .push(format!("scroll {room} to bottom: {err}"));
            }
            let downloads = Downloads {
                root: &download_dir,
                room_folders: cfg.room_folders,
            };
            let max_bytes = cfg.max_mb.saturating_mul(1024 * 1024);
            let over_budget = || deadline.is_some_and(|limit| Instant::now() >= limit);
            let mut budget_hit = false;
            // Files claimed this pass or an earlier one (seeded from
            // `ring.claimed_paths`), so the folder lookup that adopts an
            // already-downloaded file never hands the same file to two
            // attachments, in this room or any other. Also handed to
            // this room's `reconcile_room` call below, so a press promoted
            // here cannot double up with an adoption above.
            let mut claimed: HashSet<PathBuf> = ring.claimed_paths_seed();
            let mut relists = 0;
            // A refresh can change the first failed check or readable
            // evidence. Count the same skips as before those details existed.
            let mut reported_rows = HashSet::new();
            // The occurrence key already includes the expected name and size.
            let mut refused_at = HashMap::new();
            let mut remaining: Option<HashSet<String>> = None;
            'pass: loop {
                if scroll_refused {
                    break 'pass;
                }
                if should_stop() {
                    report.stopped = true;
                    break 'pass;
                }
                if over_budget() {
                    budget_hit = true;
                    break 'pass;
                }
                let rows = match ui.list_with_labels(room, &mut counts.labels) {
                    Ok(rows) => rows,
                    Err(err) => {
                        report
                            .errors
                            .push(format!("list file rows in {room}: {err}"));
                        break 'pass;
                    }
                };
                for row in &rows {
                    if let Some(reason) = &row.save_error {
                        if reported_rows.insert((row.index, reason.kind)) {
                            report.skipped += 1;
                            report.errors.push(format!(
                                "{room}: row {} skipped ({}){}. Check the file in the room and collect again",
                                row.index, reason.kind, reason.details
                            ));
                        }
                    }
                }
                let files = counts.listed_files(&rows);
                if seed.is_err() {
                    return counts.finish(report);
                }
                let targets = ring.match_pass(room, files);
                // A refresh may introduce an unrelated file at the old index.
                // Only finish the original, as-yet-unhandled occurrences.
                let outstanding = remaining.get_or_insert_with(|| {
                    targets.iter().map(|(_, key, _, _)| key.clone()).collect()
                });
                for (file, key, stable, already_captured) in targets {
                    if !outstanding.remove(&key) {
                        continue;
                    }
                    let expired = file.expiry.is_some_and(|expiry| expiry < today);
                    let too_big = file.size_bytes.is_some_and(|bytes| bytes > max_bytes);
                    if already_captured || expired || too_big {
                        if already_captured {
                            counts.captured += 1;
                        } else if expired {
                            counts.expired += 1;
                            report
                                .expired_rows
                                .push((file.name.clone(), file.time_raw.clone()));
                        } else {
                            counts.too_big += 1;
                        }
                        report.skipped += 1;
                        continue;
                    }
                    // No input occurred. These files do not consume a Save
                    // slot and cannot be adopted on a partial match.
                    let problem = if file.size_bytes.is_none() {
                        Some("no single readable file size")
                    } else if refused_at.get(&key) == Some(&file.index) {
                        Some("the driver refused this unchanged row")
                    } else {
                        None
                    };
                    if let Some(reason) = problem {
                        report.skipped += 1;
                        report.errors.push(format!(
                            "{room}: {:?} skipped ({reason}). Check the file in the room and collect again",
                            file.name
                        ));
                        continue;
                    }
                    // A parked press is still a press: it counts against the
                    // per-cycle cap like a captured or failed one.
                    if report.captured + report.failed + report.pending >= cfg.per_cycle_limit {
                        report.skipped += 1;
                        report.capped += 1;
                        continue;
                    }
                    if should_stop() {
                        report.stopped = true;
                        break 'pass;
                    }
                    if over_budget() {
                        budget_hit = true;
                        break 'pass;
                    }
                    let folder = match downloads.existing_room_dir(slug) {
                        Ok(folder) => folder,
                        Err(err) => {
                            report.failed += 1;
                            report
                                .errors
                                .push(format!("{slug}: {:?}: {err}", file.name));
                            return counts.finish(report);
                        }
                    };
                    // Already in the folder: a manual save, or a download
                    // queued behind a big one that has landed since. Adopt it
                    // instead of pressing Save again, which is what makes
                    // KakaoTalk write a `name (1)` duplicate — but only
                    // when the row's size is known, the candidate is not a
                    // stale leftover, and its path was not already claimed
                    // by an earlier adoption, promotion, or quick arrival.
                    // Files claimed earlier in this pass (or any
                    // earlier one) are excluded via `claimed`, so two
                    // genuinely identical attachments still get two presses.
                    let expiry = file.expiry.map(|expiry| expiry.to_string());
                    let message_id = messages.link(&file.name, file.time_raw.as_deref());
                    let adopt = |dir: &Path, scope: Option<&str>| {
                        adopt_existing_file(dir, &file.name, file.size_bytes, &claimed, ring, scope)
                    };
                    let existing = adopt(&download_dir, None).and_then(|found| {
                        match (found, folder.as_deref()) {
                            (None, Some(dir)) => adopt(dir, Some(slug)),
                            (found, _) => Ok(found),
                        }
                    });
                    let (saved, adopted) = match existing {
                        Err(error) => {
                            report.deferred = Some(error.clone());
                            report.errors.push(error);
                            return counts.finish(report);
                        }
                        Ok(Some(path)) => {
                            report.notes.push(format!(
                                "adopted {} for {:?} in {room} (key {key}); already in {} \
                                 — recorded without pressing Save",
                                path.display(),
                                file.name,
                                download_dir.display()
                            ));
                            (Some(path), true)
                        }
                        Ok(None) => {
                            let before = match dir_snapshot(&download_dir) {
                                Ok(files) => files,
                                Err(error) => {
                                    report.deferred = Some(error.clone());
                                    report.errors.push(error);
                                    return counts.finish(report);
                                }
                            };
                            // A file can land before the driver returns from Save.
                            let pressed_at = state::fmt_time(&ring.now());
                            let (pressed, cut_off) = match ui.press_save(room, &file) {
                                Ok(pressed) => (pressed, false),
                                Err(err) if err == SAVE_ROW_CHANGED => {
                                    if relists == MAX_ROW_RELISTS {
                                        if refused_at.contains_key(&key) {
                                            report.errors.push(format!(
                                                "{room}: file rows kept changing after {relists} refreshes. Wait for the transcript to settle and collect again"
                                            ));
                                            break 'pass;
                                        }
                                        report.skipped += 1;
                                        report.errors.push(format!(
                                            "{room}: {:?} refused after the refresh limit. Collect again when the transcript is stable",
                                            file.name
                                        ));
                                        continue;
                                    }
                                    refused_at.insert(key.clone(), file.index);
                                    relists += 1;
                                    report.notes.push(format!(
                                        "{room}: file row changed before Save. Refreshing the list ({relists}/{MAX_ROW_RELISTS})"
                                    ));
                                    outstanding.insert(key);
                                    continue 'pass;
                                }
                                // Nothing was pressed: no failure, and no
                                // further input to this room's window.
                                Err(err) if err.contains(DIALOG_OPEN) => {
                                    report.dialog_refusals += 1;
                                    report.errors.push(format!(
                                        "press Save for {:?} in {room}: {err}",
                                        file.name
                                    ));
                                    break 'pass;
                                }
                                // The old driver rejected the argument before
                                // touching the window. Stop this pass, but let
                                // normal room cleanup close the window.
                                Err(err) if err.starts_with(OUTDATED_DRIVER) => {
                                    report.failed += 1;
                                    report.errors.push(err);
                                    break 'pass;
                                }
                                // Refused before any input (not exactly one
                                // standard room window): final for the
                                // room, and a close by title may hit
                                // another window, as after a scroll refusal.
                                Err(err) if err.contains("[REFUSED]") => {
                                    report.failed += 1;
                                    report.keep_windows = true;
                                    report.errors.push(format!(
                                        "press Save for {:?} in {room}: {err}",
                                        file.name
                                    ));
                                    break 'pass;
                                }
                                // Cut off after the press may have gone
                                // through, maybe under a dialog: parked like
                                // a press, never pressed again.
                                Err(err) if err.contains(DRIVER_TIMEOUT) => {
                                    report.errors.push(format!(
                                        "press Save for {:?} in {room}: {err}; parked as pending \
                                         in case it went through; pass stopped",
                                        file.name
                                    ));
                                    (PressReply::default(), true)
                                }
                                Err(err) => {
                                    report.failed += 1;
                                    report.errors.push(format!(
                                        "press Save for {:?} in {room}: {err}",
                                        file.name
                                    ));
                                    continue;
                                }
                            };
                            // The driver answered the non-friend warning:
                            // an ordinary press from here on.
                            let accepted =
                                pressed.dialog.is_some() && pressed.confirmed == Some(true);
                            let dialog = pressed.dialog.clone().filter(|_| !accepted);
                            // Park the key before waiting: KakaoTalk downloads
                            // one file at a time, so the press only proves the
                            // download was queued, and a relay killed during
                            // the wait must never press this row again.
                            if let Some(alias) = &stable {
                                ring.pending_aliases.insert(key.clone(), alias.clone());
                            }
                            ring.add_pending(
                                room,
                                PendingFile {
                                    key: key.clone(),
                                    slug: slug.to_string(),
                                    sender: file.sender.clone(),
                                    time_raw: file.time_raw.clone(),
                                    name: file.name.clone(),
                                    size_bytes: file.size_bytes,
                                    size_label: file.size_label.clone(),
                                    expiry: expiry.clone(),
                                    pressed_at,
                                    pressed_at_is_start: true,
                                    message_id: message_id.clone(),
                                    awaiting: if cut_off {
                                        Some(AWAITING_PRESS_UNKNOWN.to_string())
                                    } else {
                                        dialog.as_ref().map(|_| AWAITING_CONFIRMATION.to_string())
                                    },
                                    dialog: dialog.clone(),
                                },
                            );
                            if let Err(err) = ring.persist() {
                                report
                                    .errors
                                    .push(format!("cannot persist file ring: {err}"));
                            }
                            if cut_off {
                                report.pending += 1;
                                report.keep_windows = true;
                                break 'pass;
                            }
                            let snapshot = pressed
                                .snapshot
                                .map(|path| format!(" (snapshot {path})"))
                                .unwrap_or_default();
                            if accepted {
                                report.confirmed += 1;
                                report.notes.push(format!(
                                    "Save for {:?} in {room}: accepted the non-friend download \
                                     warning",
                                    file.name
                                ));
                            }
                            // The file lands only once the operator answers:
                            // no wait, and no further press in this room.
                            if let Some(dialog) = dialog {
                                let stayed = if pressed.confirmed == Some(false) {
                                    "; OK was pressed but the sheet could not be confirmed gone"
                                } else {
                                    ""
                                };
                                report.awaiting += 1;
                                report.keep_windows = true;
                                report.errors.push(format!(
                                    "Save for {:?} in {room} opened a confirmation dialog \
                                     (buttons: {}){stayed}; left for the operator; collected \
                                     once it lands{snapshot}",
                                    file.name,
                                    dialog.buttons.join(", ")
                                ));
                                break 'pass;
                            }
                            // Not a dialog: recorded only, the pass goes on.
                            if let Some(seen) = pressed.observed {
                                report.errors.push(format!(
                                    "Save for {:?} in {room}: a {} that is not a dialog showed \
                                     (role {}, subrole {}, titled {}, buttons: {}); recorded \
                                     only{snapshot}",
                                    file.name,
                                    seen.owner,
                                    seen.role,
                                    seen.subrole.as_deref().unwrap_or("none"),
                                    seen.titled,
                                    seen.buttons.join(", ")
                                ));
                            }
                            let arrival = wait_for_candidates(QUICK_ARRIVAL, || {
                                download_candidates(
                                    &download_dir,
                                    &file.name,
                                    file.size_bytes,
                                    &before,
                                    |name, size, modified| {
                                        pending_owner(ring, None, name, size, modified)
                                            == Some((room, key.as_str()))
                                    },
                                )
                            });
                            match arrival {
                                Ok(path) => (path, false),
                                Err(error) => {
                                    report.pending += 1;
                                    report.deferred = Some(error.clone());
                                    report.errors.push(error);
                                    return counts.finish(report);
                                }
                            }
                        }
                    };
                    let Some(saved) = saved else {
                        // Not landed inside the quick window: the entry parked
                        // above lets reconcile_pending promote it once the
                        // file arrives.
                        report.pending += 1;
                        continue;
                    };
                    let protect = if adopted {
                        Ok(())
                    } else {
                        protect_download(&saved)
                    };
                    let saved = match protect
                        .and_then(|()| downloads.place(slug, &saved, &file.name, &claimed))
                    {
                        Ok(path) => path,
                        Err(err) => {
                            claimed.insert(saved);
                            report.failed += 1;
                            report
                                .errors
                                .push(format!("{slug}: {:?}: {err}", file.name));
                            continue;
                        }
                    };
                    claimed.insert(saved.clone());
                    let entry = Captured {
                        schema: MANIFEST_SCHEMA.to_string(),
                        chat: room.to_string(),
                        room_slug: slug.to_string(),
                        sender: file.sender.clone(),
                        name: file.name.clone(),
                        size_label: file.size_label.clone(),
                        size_bytes: file.size_bytes,
                        expiry,
                        time_raw: file.time_raw.clone(),
                        saved_path: saved.display().to_string(),
                        captured_at: capture_time(ring),
                        adopted,
                        message_id,
                    };
                    // Record only once the manifest line is durably written:
                    // a key marked captured with no manifest line would be
                    // lost for good, since the ring never offers it again.
                    match append_capture(sync_root, &entry, Some((ring, &key))) {
                        Ok(added) => {
                            ring.settle(room, &key, stable.as_deref());
                            report.captured += u32::from(added);
                            if let Err(err) = ring.persist() {
                                report
                                    .errors
                                    .push(format!("cannot persist file ring: {err}"));
                            }
                        }
                        Err(err) => {
                            report.failed += 1;
                            report
                                .errors
                                .push(format!("manifest line for {:?}: {err}", file.name));
                        }
                    }
                }
                if !outstanding.is_empty() {
                    report.errors.push(format!(
                        "{room}: {} expected file rows disappeared. Collect again when the transcript is stable",
                        outstanding.len()
                    ));
                }
                break;
            }
            if budget_hit {
                report.skipped += 1;
                report.errors.push(format!(
                    "{room}: room time budget spent; the rest of its files wait for the next \
                     cycle"
                ));
            }
            // Every loaded row was handled, a dropped file's again:
            // the room owes nothing for an earlier drop. The reconcile below
            // can mark it again.
            if report.complete() {
                ring.dropped.remove(room);
            }
            if seed.is_err() {
                return counts.finish(report);
            }
            // Whatever this room pressed (this pass or an earlier one) that
            // has landed by now, before the caller closes the window: its
            // manifest line should not wait for the next cycle. Reuses this
            // pass's `claimed` set so a promotion here cannot double up with
            // an adoption above.
            let mut reconciled = ReconcileReport::default();
            reconcile_room(
                ring,
                room,
                downloads,
                sync_root,
                today,
                &mut claimed,
                &mut reconciled,
            );
            report.captured += reconciled.promoted;
            report.errors.append(&mut reconciled.errors);
        }
    }
    counts.finish(report)
}

/// Outcome of one sweep over the pending presses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub promoted: u32,
    pub expired: u32,
    /// Awaiting-confirmation entries aged out into the ring.
    pub declined: u32,
    pub still_pending: u32,
    pub errors: Vec<String>,
}

/// Promote every pending press whose file has landed, and drop the ones that
/// never will.
///
/// KakaoTalk downloads sequentially, so a `Save` press only proves the
/// download was queued: `capture_room` parks the key and this sweep resolves
/// it. The sweep checks `download_dir` and the existing room folder even
/// when room folders are off. It matches the original or suffixed name,
/// size within 5 % of the label and unchanged size across two polls.
/// With room folders enabled the sweep may move the download before
/// appending the manifest line. Only then does it record the captured key.
/// This public wrapper always passes `room_folders = false`.
/// An entry older than
/// [`PENDING_MAX_AGE_DAYS`], or past its expiry, is dropped with a line in
/// the report: that file is not coming. One that awaited a confirmation
/// dialog moves into the captured ring instead: its dialog was
/// declined, closed or never answered, and it is not offered again.
///
/// One `claimed` set is shared across every room in this sweep (seeded from
/// `ring.claimed_paths`), so when several rooms have a pending entry with the
/// same name and size — the same physical download queued behind two file
/// bubbles — the one file on disk promotes exactly one of them; the rest
/// stay pending rather than all claiming it.
///
/// The ring is only updated in memory; the caller persists it.
pub fn reconcile_pending(
    ring: &mut FileRing,
    download_dir: &Path,
    sync_root: &Path,
    today: Date,
) -> ReconcileReport {
    reconcile_pending_with_folders(ring, download_dir, sync_root, today, false, |_| true)
}

pub(crate) fn reconcile_pending_with_folders(
    ring: &mut FileRing,
    download_dir: &Path,
    sync_root: &Path,
    today: Date,
    room_folders: bool,
    allowed: impl Fn(&str) -> bool,
) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    if let Err(err) = ring.seed(sync_root, today) {
        report.errors.push(err);
        return report;
    }
    let mut claimed = ring.claimed_paths_seed();
    let mut rooms: Vec<String> = ring.pending.keys().cloned().collect();
    rooms.sort();
    for room in rooms {
        if !allowed(&room) {
            continue;
        }
        reconcile_room(
            ring,
            &room,
            Downloads {
                root: download_dir,
                room_folders,
            },
            sync_root,
            today,
            &mut claimed,
            &mut report,
        );
    }
    report
}

/// One room's pending entries; see [`reconcile_pending`]. `claimed` is
/// shared with every other room in the same sweep (and, when called from
/// `capture_room`, with that room's adoption pass too), so one physical file
/// is never promoted twice.
///
/// A file must have been modified at or after the start of Save.
/// For legacy records only the return time is known.
/// An unparseable `pressed_at` cannot establish that a file is new enough,
/// so the entry follows the normal expiry path without promotion.
fn reconcile_room(
    ring: &mut FileRing,
    room: &str,
    downloads: Downloads<'_>,
    sync_root: &Path,
    today: Date,
    claimed: &mut HashSet<PathBuf>,
    report: &mut ReconcileReport,
) {
    let now = ring.now();
    let mut entries = ring.pending_for(room).to_vec();
    entries.sort_by(|a, b| (&a.pressed_at, &a.key).cmp(&(&b.pressed_at, &b.key)));
    for entry in entries {
        let pressed = state::parse_rfc3339(&entry.pressed_at);
        let folder = match downloads.existing_room_dir(&entry.slug) {
            Ok(folder) => folder,
            Err(err) => {
                report
                    .errors
                    .push(format!("{}: {:?}: {err}", entry.slug, entry.name));
                report.still_pending += 1;
                continue;
            }
        };
        let find = |cutoff| -> Result<Option<PathBuf>, String> {
            for dir in std::iter::once(downloads.root).chain(folder.as_deref()) {
                let scope = (dir != downloads.root).then_some(entry.slug.as_str());
                let best = |name: &str, size, modified| {
                    // A changed identity proves path reuse. A file modified
                    // before this Save could still belong to another message.
                    modified >= cutoff
                        && pending_owner(ring, scope, name, size, modified)
                            == Some((room, entry.key.as_str()))
                };
                if let Some(path) = settled_file(dir, &entry.name, entry.size_bytes, claimed, best)?
                {
                    return Ok(Some(path));
                }
            }
            Ok(None)
        };
        // An older exact name in the legacy window must not hide a
        // numbered copy that arrived after the call.
        let mut promotable = Ok(None);
        if let Some(recorded) = pressed.and_then(|time| SystemTime::try_from(time).ok()) {
            promotable = find(recorded);
            if matches!(promotable, Ok(None)) && !entry.pressed_at_is_start {
                if let Some(start) = recorded.checked_sub(LEGACY_PRESS_WINDOW) {
                    promotable = find(start);
                }
            }
        }
        let promotable = match promotable {
            Ok(path) => path,
            Err(err) => {
                report.errors.push(err);
                report.still_pending += 1;
                continue;
            }
        };
        if let Some(saved) = promotable {
            let saved = match protect_download(&saved)
                .and_then(|()| downloads.place(&entry.slug, &saved, &entry.name, claimed))
            {
                Ok(path) => path,
                Err(err) => {
                    claimed.insert(saved);
                    report
                        .errors
                        .push(format!("{}: {:?}: {err}", entry.slug, entry.name));
                    report.still_pending += 1;
                    continue;
                }
            };
            claimed.insert(saved.clone());
            let captured = Captured {
                schema: MANIFEST_SCHEMA.to_string(),
                chat: room.to_string(),
                room_slug: entry.slug.clone(),
                sender: entry.sender.clone(),
                name: entry.name.clone(),
                size_label: entry.size_label.clone(),
                size_bytes: entry.size_bytes,
                expiry: entry.expiry.clone(),
                time_raw: entry.time_raw.clone(),
                saved_path: saved.display().to_string(),
                captured_at: capture_time(ring),
                adopted: false,
                message_id: entry.message_id.clone(),
            };
            // Same order as capture_room: the manifest line first, the ring
            // only once it is durably written.
            match append_capture(sync_root, &captured, Some((ring, &entry.key))) {
                Ok(added) => {
                    ring.settle(room, &entry.key, None);
                    report.promoted += u32::from(added);
                    if let Err(err) = ring.persist() {
                        report
                            .errors
                            .push(format!("cannot persist file ring: {err}"));
                    }
                }
                Err(err) => {
                    report
                        .errors
                        .push(format!("manifest line for {:?}: {err}", entry.name));
                    report.still_pending += 1;
                }
            }
            continue;
        }
        let too_old = match pressed {
            Some(pressed) => {
                now.timestamp().duration_since(pressed)
                    >= jiff::SignedDuration::from_hours(PENDING_MAX_AGE_DAYS * 24)
            }
            // A timestamp that cannot be read cannot be aged, or verified
            // against a candidate's mtime above: drop it.
            None => true,
        };
        let expired = entry
            .expiry
            .as_deref()
            .and_then(|date| Date::strptime("%Y-%m-%d", date).ok())
            .is_some_and(|expiry| expiry < today);
        if (too_old || expired) && entry.awaiting.as_deref() == Some(AWAITING_PRESS_UNKNOWN) {
            report.still_pending += 1;
            report.errors.push(format!(
                "{:?} in {room}: Save result unknown; still protected until its file lands",
                entry.name
            ));
        } else if (too_old || expired) && entry.awaiting.is_some() {
            // Declined, closed or never answered: not offered again,
            // which would press it once more under the same dialog.
            ring.settle(room, &entry.key, None);
            report.declined += 1;
            report.errors.push(format!(
                "{:?} in {room}: confirmation declined or unanswered; not offered again; save \
                 it manually; automatic attribution is no longer available",
                entry.name
            ));
        } else if too_old || expired {
            ring.remove_pending(room, &entry.key);
            // The next open presses it again: owed until a pass of
            // the room runs to its end.
            ring.dropped.insert(room.to_string());
            report.expired += 1;
            report.errors.push(format!(
                "{:?} in {room} never arrived ({}); dropped",
                entry.name,
                if expired {
                    "past its expiry"
                } else {
                    "pressed over 3 days ago"
                }
            ));
        } else {
            report.still_pending += 1;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use tempfile::TempDir;

    #[test]
    fn append_manifest_waits_for_the_manifest_lock() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let manifest = root.join("media/captured.jsonl");
        let lock = lock_manifest(&root).unwrap();
        let mut ring = FileRing::load(&root);
        let saved = root.join("a.png");
        fs::write(&saved, [0; 1024]).unwrap();
        let entry = Captured {
            schema: MANIFEST_SCHEMA.to_string(),
            chat: "room".into(),
            room_slug: "room".into(),
            sender: None,
            name: "a.png".into(),
            size_label: "1 KB".into(),
            size_bytes: Some(1024),
            expiry: None,
            time_raw: None,
            saved_path: saved.display().to_string(),
            captured_at: capture_time(&ring),
            adopted: false,
            message_id: None,
        };
        let writer = std::thread::spawn({
            let root = root.clone();
            move || append_capture(&root, &entry, Some((&mut ring, "key")))
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!writer.is_finished(), "append must wait for the lock");
        assert!(!manifest.exists());
        drop(lock);
        writer.join().unwrap().unwrap();
        let line = fs::read_to_string(&manifest).unwrap();
        assert_eq!(line.lines().count(), 1);
        let mut renamed: Captured = serde_json::from_str(&line).unwrap();
        renamed.chat = "Renamed".into();
        let mut ring = FileRing::load(&root);
        assert!(!append_capture(&root, &renamed, Some((&mut ring, "key"))).unwrap());
        assert_eq!(fs::read_to_string(&manifest).unwrap(), line);
    }

    fn row(index: u32, has_save: bool, texts: &[&str]) -> RowSnapshot {
        RowSnapshot {
            index,
            native_sender: None,
            save_error: None,
            texts: texts.iter().map(|t| (*t).to_string()).collect(),
            has_save,
        }
    }

    fn verified_rows() -> Vec<RowSnapshot> {
        vec![
            // First file from a sender: sender text present, no time.
            row(
                0,
                true,
                &[
                    "이나래 ABC-TEAM",
                    "가람마을도서관 봄소풍준비물(Picnic Checklist) 안내문서_0507.pdf",
                    "Expiry : ~8/26/2026",
                    "Size: 62.3KB",
                    "·",
                ],
            ),
            // Next file from the same sender: no sender, no time.
            row(
                1,
                true,
                &[
                    "봄소풍준비물 구입 비용 예·결산 정리.pdf",
                    "Expiry : ~8/26/2026",
                    "Size: 83.9KB",
                    "·",
                ],
            ),
            // The bubble group's timestamp sits in its own row.
            row(2, false, &["4:00 PM"]),
            // Single-file bubble in another room: everything on one row.
            row(
                3,
                true,
                &[
                    "3:13 PM",
                    "박다온 ABC-HI",
                    "도서관 방문 관련 감상기록.hwp",
                    "Expiry : ~6/3/2026",
                    "Size: 36.5KB",
                ],
            ),
        ]
    }

    #[test]
    fn parse_rows_reads_metadata_and_carries_sender_and_time() {
        let parsed = parse_rows(&verified_rows());
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].index, 0);
        assert_eq!(parsed[0].sender.as_deref(), Some("이나래 ABC-TEAM"));
        assert_eq!(parsed[0].time_raw.as_deref(), Some("4:00 PM"));
        assert_eq!(
            parsed[0].name,
            "가람마을도서관 봄소풍준비물(Picnic Checklist) 안내문서_0507.pdf"
        );
        assert_eq!(parsed[0].expiry, Date::new(2026, 8, 26).ok());
        assert_eq!(parsed[0].size_label, "62.3KB");
        assert_eq!(parsed[0].size_bytes, Some(63795));

        // Sender carried forward, time taken from the following row.
        assert_eq!(parsed[1].sender.as_deref(), Some("이나래 ABC-TEAM"));
        assert_eq!(parsed[1].time_raw.as_deref(), Some("4:00 PM"));
        assert_eq!(parsed[1].name, "봄소풍준비물 구입 비용 예·결산 정리.pdf");
        assert_eq!(parsed[1].size_bytes, Some(85914));

        assert_eq!(parsed[2].index, 3);
        assert_eq!(parsed[2].sender.as_deref(), Some("박다온 ABC-HI"));
        assert_eq!(parsed[2].time_raw.as_deref(), Some("3:13 PM"));
        assert_eq!(parsed[2].name, "도서관 방문 관련 감상기록.hwp");
        assert_eq!(parsed[2].expiry, Date::new(2026, 6, 3).ok());
        assert_eq!(parsed[2].size_bytes, Some(37376));
    }

    /// An unread count fused with the time label is the row's
    /// own time, never its sender, and the sender is carried forward.
    #[test]
    fn parse_rows_takes_an_unread_prefixed_time_as_the_row_time() {
        let rows = vec![
            row(
                0,
                true,
                &[
                    "Nari Cho",
                    "plan.pdf",
                    "Expiry : ~10/13/2026",
                    "Size: 1.0MB",
                ],
            ),
            row(1, false, &["11:44\u{202f}AM"]),
            row(
                2,
                true,
                &[
                    "1\n3:55\u{202f}PM",
                    "budget.xlsx",
                    "Expiry : ~10/16/2026",
                    "Size: 2.0MB",
                ],
            ),
            row(
                3,
                true,
                &[
                    "12\n오후 4:38",
                    "notes.hwp",
                    "Expiry : ~10/16/2026",
                    "Size: 3.0KB",
                ],
            ),
        ];
        let parsed = parse_rows(&rows);
        assert_eq!(parsed.len(), 3);
        // A plain time keeps its exact text (no capture-key churn).
        assert_eq!(parsed[0].time_raw.as_deref(), Some("11:44\u{202f}AM"));
        assert_eq!(parsed[1].name, "budget.xlsx");
        assert_eq!(parsed[1].sender.as_deref(), Some("Nari Cho"));
        assert_eq!(parsed[1].time_raw.as_deref(), Some("3:55\u{202f}PM"));
        assert_eq!(parsed[2].name, "notes.hwp");
        assert_eq!(parsed[2].sender.as_deref(), Some("Nari Cho"));
        assert_eq!(parsed[2].time_raw.as_deref(), Some("오후 4:38"));
        assert!(!is_sender_candidate("1\n3:55\u{202f}PM"));
    }

    /// The capture key must not change when the unread count drains.
    #[test]
    fn fused_and_drained_time_labels_share_a_capture_key() {
        let parse = |label: &str| {
            let rows = vec![
                row(
                    0,
                    true,
                    &["Nari Cho", "a.pdf", "Expiry : ~10/13/2026", "Size: 1.0MB"],
                ),
                row(
                    1,
                    true,
                    &[label, "b.xlsx", "Expiry : ~10/16/2026", "Size: 2.0MB"],
                ),
            ];
            parse_rows(&rows).remove(1)
        };
        let (fused, plain) = (parse("1\n3:55\u{202f}PM"), parse("3:55\u{202f}PM"));
        assert_eq!(fused.time_raw, plain.time_raw);
        let key = |f: &FileRow| {
            file_key(
                "room",
                f.sender.as_deref(),
                f.time_raw.as_deref(),
                &f.name,
                &f.size_label,
            )
        };
        assert_eq!(key(&fused), key(&plain));
    }

    /// An unread count shown on its own (`"1"`) is never the sender or
    /// the filename, so the capture key survives the count draining.
    #[test]
    fn bare_unread_count_is_not_a_sender_and_keeps_the_capture_key() {
        let parse = |count: Option<&str>| {
            let mut texts = count.into_iter().collect::<Vec<_>>();
            texts.extend(["b.xlsx", "Expiry : ~10/16/2026", "Size: 2.0MB"]);
            let rows = vec![
                row(
                    0,
                    true,
                    &["Nari Cho", "a.pdf", "Expiry : ~10/13/2026", "Size: 1.0MB"],
                ),
                row(1, true, &texts),
                row(2, false, &["3:55\u{202f}PM"]),
            ];
            parse_rows(&rows).remove(1)
        };
        let (unread, drained) = (parse(Some("1")), parse(None));
        assert_eq!(unread.sender.as_deref(), Some("Nari Cho"));
        assert_eq!(unread.name, "b.xlsx");
        assert_eq!(unread, drained);
        let key = |f: &FileRow| {
            file_key(
                "room",
                f.sender.as_deref(),
                f.time_raw.as_deref(),
                &f.name,
                &f.size_label,
            )
        };
        assert_eq!(key(&unread), key(&drained));
        assert!(!is_sender_candidate("1"));
    }

    #[test]
    fn english_unread_labels_cannot_replace_a_file_name_or_sender() {
        let parse = |texts: &[&str]| parse_rows(&[row(0, true, texts)]).remove(0);
        let key = |file: &FileRow| {
            file_key(
                "sample",
                file.sender.as_deref(),
                file.time_raw.as_deref(),
                &file.name,
                &file.size_label,
            )
        };
        for clock in ["3:55 PM", "3:55 PM", "3:55PM", "15:55"] {
            let joined = format!("{clock}, Unread 7");
            let plain = parse(&["Sample A", "sample.pdf", "Size: 1KB", clock]);
            assert_eq!(plain.time_raw.as_deref(), Some(clock));
            for texts in [
                vec!["Sample A", &joined, "sample.pdf", "Size: 1KB", "Unread 6"],
                vec!["Sample A", "Unread 6", "sample.pdf", "Size: 1KB", &joined],
                vec!["Sample A", "Unread 7", "sample.pdf", "Size: 1KB", clock],
            ] {
                let file = parse(&texts);
                assert_eq!(file, plain);
                assert_eq!(key(&file), key(&plain));
            }
            assert!(!is_sender_candidate(&joined));
        }
        assert!(!is_sender_candidate("Unread 7"));
        assert!(!is_time("Unread 7"));
        let file = parse(&["Unread 7", "sample.pdf", "Size: 1KB"]);
        assert_eq!((file.sender, file.time_raw), (None, None));
    }

    #[test]
    fn parse_rows_ignores_rows_without_save_or_filename() {
        let rows = vec![
            // No Save button: never a file, even though it looks like one.
            row(0, false, &["이나래", "안내문서.pdf", "Size: 1.0KB"]),
            // Has Save, but nothing is left once the time and size labels
            // are dropped: no text can be the filename.
            row(1, true, &["3:13 PM", "Size: 1.0KB"]),
        ];
        assert!(parse_rows(&rows).is_empty());
    }

    #[test]
    fn file_sender_uses_the_intervening_message_and_unknown_does_not_reuse_a_name() {
        let raw = r#"{"index":0,"message_index":0,"transcript":{"x":0,"y":0,"w":600,"h":700},"texts":["A","first.pdf","Size: 1KB"],"has_save":true,"items":[{"role":"AXStaticText","value":"A"},{"role":"AXStaticText","value":"first.pdf","frame":{"x":85,"y":80,"w":160,"h":32}},{"role":"AXButton","title":"Save"}]}
{"index":1,"message_index":1,"transcript":{"x":0,"y":0,"w":600,"h":700},"texts":["B"],"items":[{"role":"AXStaticText","value":"B"},{"role":"AXTextArea","value":"A text message","frame":{"x":85,"y":160,"w":160,"h":32}}]}
{"index":2,"message_index":2,"transcript":{"x":0,"y":0,"w":600,"h":700},"texts":["second.pdf","Size: 1KB"],"has_save":true,"items":[{"role":"AXStaticText","value":"second.pdf","frame":{"x":85,"y":240,"w":160,"h":32}},{"role":"AXButton","title":"Save"}]}"#;
        let files = parse_rows(&parse_helper_rows(raw, &mut BTreeSet::new()));
        assert_eq!(files[0].sender.as_deref(), Some("A"));
        assert_eq!(files[1].sender.as_deref(), Some("B"));
        let older = parse_rows(&[
            row(0, true, &["A", "first.pdf"]),
            row(1, false, &["B", "text"]),
            row(2, true, &["second.pdf"]),
        ]);
        assert_eq!(older[1].sender, None);
    }

    #[test]
    fn an_extensionless_filename_can_equal_a_separate_sender_label() {
        let save = |index: usize, texts: &[&str]| {
            let mut items: Vec<_> = texts
                .iter()
                .map(|text| {
                    serde_json::json!({
                        "role": "AXStaticText", "value": text,
                        "frame": {"x": 70, "y": 120, "w": 140, "h": 32}
                    })
                })
                .collect();
            items.push(serde_json::json!({"role": "AXButton", "title": "Save"}));
            serde_json::json!({
                "index": index, "message_index": index, "has_save": true,
                "transcript": {"x": 0, "y": 0, "w": 600, "h": 700},
                "texts": texts, "items": items
            })
            .to_string()
        };
        let raw = [
            save(0, &["Brook", "first.pdf"]),
            save(1, &["Reed", "Reed"]),
            save(2, &["Sprout"]),
        ]
        .join("\n");
        let files = parse_rows(&parse_helper_rows(&raw, &mut BTreeSet::new()));
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].sender.as_deref(), Some("Brook"));
        assert_eq!(files[1].name, "Reed");
        assert_eq!(files[1].sender.as_deref(), Some("Reed"));
        assert_eq!(files[2].name, "Sprout");
        assert_eq!(files[2].sender.as_deref(), Some("Reed"));
    }

    #[test]
    fn parse_rows_excludes_invalid_expiry_labels_from_names_and_senders() {
        for label in ["Expiry : ~13/40/2026", "만료 : ~2026.2.30", "~2032.06.31"] {
            let files = parse_rows(&[
                row(0, true, &[label, "Size: 1KB"]),
                row(1, true, &["Orchard", "notes", label, "Size: 1KB"]),
                row(2, true, &[label, "draft.pdf"]),
                row(3, false, &[label, "previous.pdf"]),
                row(4, true, &["next.pdf"]),
            ]);
            assert_eq!(files.len(), 3);
            assert_eq!(files[0].name, "notes");
            assert_eq!(files[0].sender.as_deref(), Some("Orchard"));
            assert_eq!(files[1].sender.as_deref(), Some("Orchard"));
            assert_eq!(files[2].sender, None);
            assert!(files.iter().all(|file| file.expiry.is_none()));
        }
        for name in [
            "Expiry notes",
            "만료 예정",
            "~2032.06.31 draft",
            "~2032.06.31.pdf",
        ] {
            assert!(!is_expiry_text(name));
        }
    }

    #[test]
    fn expiry_words_and_date_ranges_are_saved_as_part_of_the_filename() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let names = [
            "Expiry plan.pdf",
            "만료 예정.pdf",
            "Plan 2000-01-01 ~2000-01-02 draft.pdf",
        ];
        let mut ui = FakeUi::new(downloads.path(), Vec::new());
        for (index, name) in names.iter().enumerate() {
            assert!(parse_expiry(name).is_none());
            ui.rows.push(row(
                index as u32,
                true,
                &[name, "Expiry : ~6/3/2027", "Size: 1KB"],
            ));
            ui = ui.with_save(index as u32, name, 1024);
        }
        let report = capture_room(
            &ui,
            &mut FileRing::default(),
            &files_config(downloads.path()),
            "Room",
            "room",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(report.captured, 3, "{:?}", report.errors);
        for (line, expected) in manifest_values(sync.path()).iter().zip(names) {
            assert_eq!(line["name"], expected);
            assert_eq!(line["expiry"], "2027-06-03");
        }
    }

    #[test]
    fn correcting_the_sender_keeps_an_expiry_based_capture_settled() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        let old = file_key("Room", Some("A"), None, "notes.pdf", "1KB");
        let stable = stable_key("Room", "notes.pdf", "1KB", "2027-06-03");
        ring.settle("Room", &old, Some(&stable));
        ring.persist().unwrap();
        let ui = FakeUi::new(
            downloads.path(),
            vec![row(
                0,
                true,
                &["B", "notes.pdf", "Expiry : ~6/3/2027", "Size: 1KB"],
            )],
        );
        let report = capture_room(
            &ui,
            &mut FileRing::load(state.path()),
            &files_config(downloads.path()),
            "Room",
            "room",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(report.skipped, 1);
        assert_eq!(ui.calls(), ["scroll", "list"]);
    }

    fn fixture_driver_rows(dump: &crate::native::ReadDump) -> Vec<RowSnapshot> {
        // Dump types intentionally only Deserialize. Use the original JSON
        // fixture to encode the driver's backwards-compatible rows contract.
        let json: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/native/own-file-run-label.json"))
                .unwrap();
        let lines = dump
            .rows
            .iter()
            .zip(json["rows"].as_array().unwrap())
            .map(|(row, raw)| {
                let texts: Vec<_> = row
                    .items
                    .iter()
                    .filter(|item| item.role == "AXStaticText")
                    .filter_map(|item| item.value.as_ref())
                    .collect();
                let has_save = row.items.iter().any(|item| {
                    item.role == "AXButton"
                        && (item.title.as_deref() == Some("Save")
                            || item.description.as_deref() == Some("Save"))
                });
                serde_json::json!({"index":row.index,"texts":texts,"has_save":has_save,
                "items":raw["items"],"frame":raw["frame"],"transcript":json["transcript"], "message_index":row.index})
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        parse_helper_rows(&lines, &mut BTreeSet::new())
    }

    #[test]
    fn a_nested_save_row_uses_its_logical_parent_time_and_own_press_index() {
        let source: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/native/own-file-run-label.json"))
                .unwrap();
        let mut message = source["rows"][3].clone();
        // The logical file parent owns its label, while its nested row owns
        // the filename and Save. Native read collects both into one message.
        message["items"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "role":"AXStaticText","value":"4:51 PM",
                "frame":{"x":490,"y":520,"w":45,"h":16}
            }));
        let parent = serde_json::json!({"index":1,"message_index":1,"texts":["4:51 PM"],
            "has_save":false,"items":message["items"],"frame":message["frame"],"transcript":source["transcript"]});
        let child = serde_json::json!({"index":2,"message_index":1,
            "texts":["survey-notes-draft.pdf","Size: 371.6KB"],"has_save":true,
            "items":message["items"],"frame":message["frame"],"transcript":source["transcript"]});
        let raw = format!("{parent}\n{child}");
        let files = parse_rows(&parse_helper_rows(&raw, &mut BTreeSet::new()));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].index, 2);
        assert_eq!(files[0].time_raw.as_deref(), Some("4:51 PM"));
        let mut dump: crate::native::ReadDump =
            crate::native::parse_dump(&source.to_string()).unwrap();
        dump.rows = vec![serde_json::from_value(message).unwrap()];
        assert_eq!(
            crate::native::extract_messages(&dump, 30).messages[0].time_raw,
            files[0].time_raw.as_deref().unwrap()
        );
    }

    /// The actual intervening member label makes distance-only
    /// matching choose 4:48 for the first file. Driver raw metadata resolves
    /// both own files to 4:51 with the native rule and preserves the message links.
    #[test]
    fn the_own_file_run_fixture_links_the_files_to_their_messages() {
        let dump =
            crate::native::parse_dump(include_str!("../fixtures/native/own-file-run-label.json"))
                .unwrap();
        let out = crate::native::extract_messages(&dump, 30);
        let reference = "2026-10-03T17:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let mut index = MessageIndex::default();
        for message in &out.messages {
            if message.attachment_names.is_empty() {
                continue;
            }
            let envelope = crate::kakao::build_envelope(
                &dump.chat,
                "room",
                message,
                &reference,
                1,
                crate::kakao::ENGINE_NATIVE,
            );
            index.add_message(
                &message.attachment_names,
                &envelope.message.id,
                &message.time_raw,
                true,
            );
        }
        let rows = fixture_driver_rows(&dump);
        assert_eq!(rows[3].index, 3);
        let parsed = parse_rows(&rows);
        assert_eq!(parsed.len(), 2);
        for file in &parsed {
            let native = out
                .messages
                .iter()
                .find(|message| {
                    message
                        .attachment_names
                        .iter()
                        .any(|name| name == &file.name)
                })
                .unwrap();
            assert_eq!(native.time_raw, "4:51 PM");
            assert_eq!(file.time_raw.as_deref(), Some(native.time_raw.as_str()));
            assert_eq!(
                index.link(&file.name, file.time_raw.as_deref()),
                Some(
                    crate::kakao::build_envelope(
                        &dump.chat,
                        "room",
                        native,
                        &reference,
                        1,
                        crate::kakao::ENGINE_NATIVE,
                    )
                    .message
                    .id
                )
            );
        }
    }

    #[test]
    fn parse_rows_accepts_an_extensionless_or_unknown_extension_filename() {
        let rows = vec![
            row(
                0,
                true,
                &["최라온", "회의록", "Expiry : ~9/30/2026", "Size: 12.0KB"],
            ),
            // No sender text on this bubble: carried forward from above.
            row(
                1,
                true,
                &["report.pages", "Expiry : ~9/30/2026", "Size: 1.2MB"],
            ),
        ];
        let parsed = parse_rows(&rows);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].sender.as_deref(), Some("최라온"));
        assert_eq!(parsed[0].name, "회의록");
        assert_eq!(parsed[0].expiry, Date::new(2026, 9, 30).ok());
        assert_eq!(parsed[0].size_bytes, Some(12288));
        assert_eq!(parsed[1].sender.as_deref(), Some("최라온"));
        assert_eq!(parsed[1].name, "report.pages");
    }

    #[test]
    fn save_labels_match_the_driver() {
        let examples: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/save-labels.json")).unwrap();
        let mut mismatches = Vec::new();
        for example in examples {
            let texts: Vec<_> = example["texts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap())
                .collect();
            let files = parse_rows(&[row(0, true, &texts)]);
            if files.len() != 1
                || files[0].name != example["name"]
                || files[0].size_label != example["size"]
            {
                mismatches.push(example["label"].clone());
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn parse_size_uses_1024_based_units() {
        assert_eq!(parse_size("36.5KB"), Some(37376));
        assert_eq!(parse_size("Size: 36.5KB"), Some(37376));
        assert_eq!(parse_size("867.9KB"), Some(888730));
        assert_eq!(parse_size("2.3MB"), Some(2411725));
        assert_eq!(parse_size("1.2GB"), Some(1288490189));
        assert_eq!(parse_size("Size: 512 B"), Some(512));
        assert_eq!(parse_size("Size:  4 KB"), Some(4096));
        assert_eq!(parse_size("3:13 PM"), None);
        assert_eq!(parse_size("보고서.pdf"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn parse_expiry_handles_us_and_korean_forms() {
        let expected = Date::new(2026, 8, 26).ok();
        assert_eq!(parse_expiry("Expiry : ~8/26/2026"), expected);
        assert_eq!(parse_expiry("만료 : ~2026.8.26"), expected);
        assert_eq!(parse_expiry("~2026-08-26"), expected);
        assert_eq!(
            parse_expiry("Expiry : ~6/3/2026"),
            Date::new(2026, 6, 3).ok()
        );
        assert_eq!(parse_expiry("Expiry : ~13/40/2026"), None);
        assert_eq!(parse_expiry("Size: 36.5KB"), None);
    }

    #[test]
    fn file_key_is_stable_and_name_sensitive() {
        let key = file_key("방", Some("박다온"), Some("3:13 PM"), "a.hwp", "36.5KB");
        assert_eq!(
            key,
            file_key("방", Some("박다온"), Some("3:13 PM"), "a.hwp", "36.5KB")
        );
        assert_eq!(key.len(), 64);
        assert_ne!(
            key,
            file_key("방", Some("박다온"), Some("3:13 PM"), "b.hwp", "36.5KB")
        );
        assert_ne!(
            key,
            file_key("방", None, Some("3:13 PM"), "a.hwp", "36.5KB")
        );
    }

    #[test]
    fn file_ring_roundtrips_and_survives_a_corrupt_file() {
        let dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(dir.path());
        assert!(!ring.contains("방", "k1"));
        ring.record("방", "k1");
        ring.record("방", "k1");
        ring.record("방", "k2");
        ring.save(dir.path()).unwrap();

        let reloaded = FileRing::load(dir.path());
        assert!(reloaded.contains("방", "k1"));
        assert!(reloaded.contains("방", "k2"));
        assert!(!reloaded.contains("다른방", "k1"));
        assert_eq!(reloaded.ring_len("방"), 2);

        fs::write(dir.path().join("files.json"), "{ not json").unwrap();
        assert!(any_awaiting(dir.path()));
        assert!(pending_confirmations(dir.path()).is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("files.json")).unwrap(),
            "{ not json"
        );
        assert_eq!(FileRing::load(dir.path()).ring_len("방"), 0);
        let backup = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|file| {
                file.file_name()
                    .to_string_lossy()
                    .starts_with("files.json.corrupt-")
            })
            .unwrap();
        assert_eq!(fs::read_to_string(backup.path()).unwrap(), "{ not json");
    }

    #[test]
    fn parse_row_lines_reads_the_applescript_output() {
        let raw = "0\t1\tsender\u{1f}a.pdf\u{1f}Size: 1.0KB\n1\t0\t4:00 PM\nbroken";
        let rows = parse_row_lines(raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 0);
        assert!(rows[0].has_save);
        assert_eq!(rows[0].texts, vec!["sender", "a.pdf", "Size: 1.0KB"]);
        assert!(!rows[1].has_save);
        assert_eq!(rows[1].texts, vec!["4:00 PM"]);
    }

    #[test]
    fn wait_for_download_returns_a_file_that_appears_late() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("보고서.hwp");
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            fs::write(&path, vec![b'x'; 1024]).unwrap();
        });
        let found = wait_for_download(
            dir.path(),
            "보고서.hwp",
            Some(1024),
            &HashSet::new(),
            Duration::from_secs(5),
        );
        handle.join().unwrap();
        assert_eq!(found.unwrap(), Some(dir.path().join("보고서.hwp")));
    }

    #[test]
    fn wait_for_download_accepts_the_duplicate_name_form() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("보고서.hwp"), vec![b'x'; 1024]).unwrap();
        let before = dir_snapshot(dir.path()).unwrap();
        fs::write(dir.path().join("보고서 (1).hwp"), vec![b'x'; 1024]).unwrap();

        let found = wait_for_download(
            dir.path(),
            "보고서.hwp",
            Some(1024),
            &before,
            Duration::from_secs(5),
        );
        assert_eq!(found.unwrap(), Some(dir.path().join("보고서 (1).hwp")));
    }

    #[test]
    fn wait_for_download_rejects_a_size_mismatch() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("보고서.hwp"), vec![b'x'; 4096]).unwrap();
        let found = wait_for_download(
            dir.path(),
            "보고서.hwp",
            Some(1024),
            &HashSet::new(),
            Duration::from_millis(400),
        );
        assert_eq!(found.unwrap(), None);
    }

    // KakaoTalk for Mac writes downloaded Korean filenames NFD-normalized
    // while the accessibility tree reports them NFC; name_matches must
    // compare both sides normalized or every Korean name fails to match.
    #[test]
    fn name_matches_an_nfd_disk_entry_against_an_nfc_row_name() {
        let name = "보고서.hwp"; // as read from the accessibility tree (NFC)
        let nfd_stem: String = "보고서".nfd().collect();

        let exact: String = format!("{nfd_stem}.hwp");
        assert!(name_matches(&exact, name));

        let duplicate: String = format!("{nfd_stem} (1).hwp");
        assert!(name_matches(&duplicate, name));
    }

    #[test]
    fn name_matches_still_matches_an_ascii_name() {
        assert!(name_matches("report.pdf", "report.pdf"));
        assert!(name_matches("report (1).pdf", "report.pdf"));
        assert!(!name_matches("other.pdf", "report.pdf"));
    }

    // -----------------------------------------------------------------
    // capture_room

    struct FakeUi {
        /// The loaded transcript rows, served on every listing.
        rows: Vec<RowSnapshot>,
        download_dir: PathBuf,
        /// row index -> (saved file name, byte length)
        saves: HashMap<u32, (String, usize)>,
        save_fails: bool,
        /// row index -> what the driver saw after that press
        replies: HashMap<u32, PressReply>,
        /// What the scroll fails with, if it does.
        scroll_error: Option<String>,
        /// What every press fails with, if it does.
        press_error: Option<String>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeUi {
        fn new(dir: &Path, rows: Vec<RowSnapshot>) -> Self {
            Self {
                rows,
                download_dir: dir.to_path_buf(),
                saves: HashMap::new(),
                save_fails: false,
                replies: HashMap::new(),
                scroll_error: None,
                press_error: None,
                calls: RefCell::new(Vec::new()),
            }
        }

        fn with_save(mut self, index: u32, name: &str, len: usize) -> Self {
            self.saves.insert(index, (name.to_string(), len));
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl RoomFileUi for FakeUi {
        fn scroll_to_bottom(&self, _room: &str) -> Result<(), String> {
            self.calls.borrow_mut().push("scroll".to_string());
            match &self.scroll_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }

        fn list_rows(&self, _room: &str) -> Result<Vec<RowSnapshot>, String> {
            self.calls.borrow_mut().push("list".to_string());
            Ok(self.rows.clone())
        }

        fn press_save(&self, _room: &str, file: &FileRow) -> Result<PressReply, String> {
            let row_index = file.index;
            self.calls.borrow_mut().push(format!("save:{row_index}"));
            if self.save_fails {
                return Err("button vanished".to_string());
            }
            if let Some(err) = &self.press_error {
                return Err(err.clone());
            }
            if let Some((name, len)) = self.saves.get(&row_index) {
                let mut saved = fs::File::create(self.download_dir.join(name)).unwrap();
                saved.write_all(&vec![b'x'; *len]).unwrap();
                // A coarse filesystem clock can otherwise predate this press.
                saved.set_modified(SystemTime::now()).unwrap();
            }
            Ok(self.replies.get(&row_index).cloned().unwrap_or_default())
        }

        fn close_window(&self, _room: &str) -> Result<(), String> {
            self.calls.borrow_mut().push("close".to_string());
            Ok(())
        }
    }

    /// The driver's refusal while the room's window has a sheet, as
    /// `run_driver` surfaces it.
    fn dialog_refusal(subcommand: &str, room: &str) -> String {
        format!("{DRIVER_NAME} {subcommand}: [REFUSED] {DIALOG_OPEN} ('{room}')")
    }

    /// A dialog as the driver reports it, in invented wording: none has been
    /// observed yet.
    fn test_dialog() -> SaveDialog {
        SaveDialog {
            owner: "sheet".to_string(),
            role: "AXSheet".to_string(),
            subrole: None,
            titled: false,
            texts: vec!["Download a file from someone who is not a friend?".to_string()],
            buttons: vec!["Download".to_string(), "Cancel".to_string()],
        }
    }

    fn files_config(download_dir: &Path) -> FilesConfig {
        FilesConfig {
            enabled: true,
            download_dir: Some(download_dir.display().to_string()),
            ..FilesConfig::default()
        }
    }

    fn manifest_lines(sync_root: &Path) -> Vec<String> {
        fs::read_to_string(sync_root.join("media/captured.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub(crate) fn manifest_sample() -> Captured {
        Captured {
            schema: MANIFEST_SCHEMA.into(),
            chat: "Room Z".into(),
            room_slug: "room-z".into(),
            sender: Some("sender-z".into()),
            name: "sample-z.png".into(),
            size_label: "1 KB".into(),
            size_bytes: Some(1024),
            expiry: Some("2026-09-10".into()),
            time_raw: Some("12:00 PM".into()),
            saved_path: "downloads/sample-z.png".into(),
            captured_at: "2026-09-02T12:01:00+09:00".into(),
            adopted: false,
            message_id: None,
        }
    }

    #[test]
    fn late_links_do_not_seed_extra_ordinals_or_reorder_recent_files() {
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut first = manifest_sample();
        let mut second = first.clone();
        second.saved_path = "downloads/sample-z (1).png".into();
        append_manifest(sync.path(), &first).unwrap();
        append_manifest(sync.path(), &second).unwrap();
        first.message_id = Some("linked".into());
        append_manifest(sync.path(), &first).unwrap();
        first.schema = "unknown".into();
        first.message_id = None;
        append_manifest(sync.path(), &first).unwrap();

        let mut ring = FileRing::default();
        ring.seed(sync.path(), today()).unwrap();
        assert_eq!(ring.stable["Room Z"].len(), 2);
        let recent = recent_files(sync.path(), state.path(), 10).unwrap();
        assert_eq!(recent.len(), 2);
        assert!(!recent[0].linked && recent[1].linked);
        assert_eq!(
            recent_files(sync.path(), state.path(), 1).unwrap(),
            recent[..1]
        );
    }

    #[test]
    fn latest_capture_distinguishes_a_link_from_path_reuse() {
        let sync = TempDir::new().unwrap();
        let manifest = sync.path().join("media/captured.jsonl");
        let mut first = manifest_sample();
        append_manifest(sync.path(), &first).unwrap();
        first.message_id = Some("linked".into());
        append_manifest(sync.path(), &first).unwrap();
        let (current, reused) = latest_capture(&manifest, &first.saved_path).unwrap();
        assert!(!reused);
        assert_eq!(current.unwrap().message_id, first.message_id);

        let mut replacement = manifest_sample();
        replacement.captured_at = "2026-09-02T12:01:01+09:00".into();
        append_manifest(sync.path(), &replacement).unwrap();
        append_manifest(sync.path(), &first).unwrap();
        let (current, reused) = latest_capture(&manifest, &first.saved_path).unwrap();
        assert!(reused);
        assert_eq!(current.unwrap().captured_at, replacement.captured_at);
    }

    fn today() -> Date {
        Date::new(2026, 9, 2).unwrap()
    }

    #[test]
    fn room_folders_move_quick_arrivals_and_preserve_flat_defaults() {
        for enabled in [false, true] {
            let root = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let mut cfg = files_config(root.path());
            cfg.room_folders = enabled;
            let name = "item.pdf";
            let ui = FakeUi::new(root.path(), vec![row(0, true, &[name, "Size: 1KB"])])
                .with_save(0, name, 1024);
            let mut ring = FileRing::default();
            let report = capture_room(
                &ui,
                &mut ring,
                &cfg,
                "",
                "a-1",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert_eq!(report.captured, 1, "{:?}", report.errors);
            let folder = root.path().join("a-1");
            let target = if enabled {
                folder.join(name)
            } else {
                root.path().join(name)
            };
            assert!(target.is_file() && ring.path_claimed(&target));
            assert_eq!(root.path().join(name).exists(), !enabled);
            assert_eq!(folder.exists(), enabled);
            let lines = manifest_lines(sync.path());
            assert_eq!(lines.len(), 1);
            let captured: Captured = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(Path::new(&captured.saved_path), target);
            assert!(!captured.adopted);
        }
    }

    #[test]
    fn room_folders_recover_link_and_unlink_without_another_press_or_line() {
        for interrupted_link in [true, false] {
            let root = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let mut cfg = files_config(root.path());
            cfg.room_folders = true;
            let folder = root.path().join("r");
            fs::create_dir(&folder).unwrap();
            let name = "item.pdf";
            let source = root.path().join(name);
            let target = folder.join(name);
            fs::write(&target, vec![0; 1024]).unwrap();
            if interrupted_link {
                fs::hard_link(&target, &source).unwrap();
            }
            let ui = FakeUi::new(root.path(), vec![row(0, true, &[name, "Size: 1KB"])]);
            // Lose only the ring update after the append, preserving the
            // private receipt just as a restart after the append would.
            let state = TempDir::new().unwrap();
            for expected in [1, 0] {
                if expected == 0 {
                    fs::remove_file(state.path().join("files.json")).unwrap();
                }
                let mut ring = FileRing::load(state.path());
                let report = capture_room(
                    &ui,
                    &mut ring,
                    &cfg,
                    "",
                    "r",
                    sync.path(),
                    today(),
                    &MessageIndex::default(),
                    &|| false,
                    None,
                );
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                assert_eq!(report.captured, expected);
                assert!(ring.path_claimed(&target));
                assert!(!source.exists());
                assert_eq!(manifest_lines(sync.path()).len(), 1);
                assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
            }
            assert!(!ui.calls().iter().any(|call| call.starts_with("save:")));
        }
    }

    #[test]
    fn room_folders_disabled_after_failed_append_recovers_and_keeps_new_files_flat() {
        let root = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let mut cfg = files_config(root.path());
        cfg.room_folders = true;
        let name = "item.pdf";
        let next = "next.pdf";
        let ui = FakeUi::new(root.path(), vec![row(0, true, &[name, "Size: 1KB"])])
            .with_save(0, name, 1024);
        let pass = |ui: &FakeUi, cfg: &FilesConfig, ring: &mut FileRing| {
            capture_room(
                ui,
                ring,
                cfg,
                "",
                "a-1",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            )
        };
        let mut ring = FileRing::default();
        // Block the append only after seeding so the first pass can press Save.
        ring.seed(sync.path(), today()).unwrap();
        fs::write(sync.path().join("media"), b"").unwrap();
        assert_eq!(pass(&ui, &cfg, &mut ring).failed, 1);
        let moved = root.path().join("a-1").join(name);
        assert!(moved.is_file() && !root.path().join(name).exists());
        fs::remove_file(sync.path().join("media")).unwrap();

        // A restart without the pending entry must still adopt the moved file.
        cfg.room_folders = false;
        let mut ring = FileRing::default();
        let ui = FakeUi::new(
            root.path(),
            vec![
                row(0, true, &[name, "Size: 1KB"]),
                row(1, true, &[next, "Size: 1KB"]),
            ],
        )
        .with_save(0, name, 1024)
        .with_save(1, next, 1024);
        assert_eq!(pass(&ui, &cfg, &mut ring).captured, 2);
        assert_eq!(pass(&ui, &cfg, &mut ring).captured, 0);
        assert!(!ui.calls().iter().any(|call| call == "save:0"));
        assert!(ring.path_claimed(&moved));
        assert!(ring.path_claimed(&root.path().join(next)));
        assert!(!root.path().join(name).exists());
        assert_eq!(manifest_lines(sync.path()).len(), 2);
    }

    #[test]
    fn room_folders_pending_collision_survives_failed_append_and_restart() {
        let root = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        let name = "item.pdf";
        let key = file_key("", None, None, name, "1.0KB");
        let entry = PendingFile {
            sender: None,
            time_raw: None,
            expiry: None,
            ..pending_entry(&key, name, 1024, &now_local_string())
        };
        let slug = entry.slug.clone();
        let folder = root.path().join(&entry.slug);
        fs::create_dir(&folder).unwrap();
        // A stale exact match must not hide the fresh suffixed download.
        let occupant = folder.join(name);
        fs::write(&occupant, vec![0; 1024]).unwrap();
        fs::File::open(&occupant)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(5 * 24 * 60 * 60))
            .unwrap();
        ring.add_pending("", entry);
        ring.persist().unwrap();
        let run = |ring: &mut FileRing| {
            reconcile_pending_with_folders(ring, root.path(), sync.path(), today(), true, |_| true)
        };
        assert_eq!(run(&mut ring).still_pending, 1);
        fs::write(root.path().join(name), vec![1; 1024]).unwrap();
        fs::write(sync.path().join("media"), b"").unwrap();
        assert_eq!(run(&mut ring).still_pending, 1);
        assert_eq!(ring.ring_len(""), 0);
        let target = folder.join("item (1).pdf");
        assert_eq!(fs::read(&target).unwrap(), vec![1; 1024]);
        assert_eq!(fs::read(&occupant).unwrap(), vec![0; 1024]);
        fs::remove_file(sync.path().join("media")).unwrap();
        let mut ring = FileRing::load(state.path());
        // Recovery also works if room folders were disabled before restart.
        assert_eq!(
            reconcile_pending(&mut ring, root.path(), sync.path(), today()).promoted,
            1
        );
        assert!(ring.path_claimed(&target));
        assert_eq!(run(&mut ring).promoted, 0);
        let ui = FakeUi::new(root.path(), vec![row(0, true, &[name, "Size: 1.0KB"])]);
        let pass = capture_room(
            &ui,
            &mut ring,
            &files_config(root.path()),
            "",
            &slug,
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(pass.skipped, 1);
        assert!(!ui.calls().iter().any(|call| call.starts_with("save:")));
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 1);
        let captured: Captured = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(Path::new(&captured.saved_path), target);
    }

    #[test]
    fn room_folders_errors_identify_the_slug_and_file_before_press_and_on_retry() {
        let root = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let name = "item.pdf";
        let mut cfg = files_config(root.path());
        cfg.room_folders = true;
        let mut ring = FileRing::default();
        let entry = pending_entry("key", name, 1024, &now_local_string());
        let slug = entry.slug.clone();
        fs::write(root.path().join(&slug), b"").unwrap();
        let ui = FakeUi::new(root.path(), vec![row(0, true, &[name, "Size: 1KB"])]);
        let pass = capture_room(
            &ui,
            &mut ring,
            &cfg,
            "",
            &slug,
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(pass.failed, 1);
        assert!(!ui.calls().iter().any(|call| call.starts_with("save:")));
        ring.add_pending("", entry);
        let retry = reconcile_pending_with_folders(
            &mut ring,
            root.path(),
            sync.path(),
            today(),
            true,
            |_| true,
        );
        for errors in [pass.errors, retry.errors] {
            assert!(errors.iter().any(|err| err.contains(&slug)
                && err.contains(name)
                && err.contains("non-directory")));
        }
    }

    #[test]
    fn new_downloads_are_private_and_links_cannot_redirect_permission_changes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("report.txt");
        let link = dir.path().join("shortcut");
        fs::write(&file, "invented").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&file, &link).unwrap();
        assert!(protect_download(&link).is_err());
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o644
        );
        protect_download(&file).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn room_folders_refuse_unsafe_components_and_symlinks() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let downloads = Downloads {
            root: root.path(),
            room_folders: true,
        };
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        let source = root.path().join("item");
        fs::write(&source, b"saved").unwrap();
        for (slug, name) in [
            ("link", "item"),
            ("../outside", "item"),
            ("", "item"),
            ("safe", "../item"),
        ] {
            assert!(downloads
                .place(slug, &source, name, &HashSet::new())
                .is_err());
        }
        assert_eq!(fs::read(&source).unwrap(), b"saved");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    // A fresh load on every pass exercises both pending and settled records.
    fn expiry_pass(
        downloads: &Path,
        sync: &Path,
        state: &Path,
        expiry: &str,
        saved: &str,
    ) -> (CaptureReport, Vec<String>) {
        let rows = vec![row(
            0,
            true,
            &["orchard.pdf", expiry, "Size: 1.0KB", "1:00 PM"],
        )];
        let ui = FakeUi::new(downloads, rows).with_save(0, saved, 1024);
        let report = capture_room(
            &ui,
            &mut FileRing::load(state),
            &files_config(downloads),
            "Orchard",
            "orchard",
            sync,
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        (report, ui.calls())
    }

    #[test]
    fn different_expiry_saves_once_per_date_across_restarts() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let name = "orchard.pdf";
        let pass = |expiry, saved| {
            let (report, calls) =
                expiry_pass(downloads.path(), sync.path(), state.path(), expiry, saved);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            (report.captured, calls)
        };
        for (expiry, saved) in [
            ("Expiry : ~6/3/2027", name),
            ("Expiry : ~6/4/2027", "orchard (1).pdf"),
        ] {
            let (captured, calls) = pass(expiry, saved);
            assert_eq!(calls, ["scroll", "list", "save:0"]);
            assert_eq!(captured, 1);
            assert_eq!(pass(expiry, saved).1, ["scroll", "list"]);
        }
        assert_eq!(pass("Expiry : ~6/3/2027", name).1, ["scroll", "list"]);
        let dates: Vec<_> = manifest_lines(sync.path())
            .iter()
            .map(|line| {
                serde_json::from_str::<Captured>(line)
                    .unwrap()
                    .expiry
                    .unwrap()
            })
            .collect();
        assert_eq!(dates, ["2027-06-03", "2027-06-04"]);

        // An upgrade with only the date-free key cannot prove a different expiry.
        let mut legacy = FileRing {
            seeded: true,
            ..FileRing::default()
        };
        legacy.record(
            "Orchard",
            &file_key("Orchard", None, Some("1:00 PM"), name, "1.0KB"),
        );
        legacy.save(state.path()).unwrap();
        let before = fs::read(state.path().join("files.json")).unwrap();
        assert_eq!(
            pass("Expiry : ~6/4/2027", "orchard (2).pdf").1,
            ["scroll", "list"]
        );
        assert_eq!(fs::read(state.path().join("files.json")).unwrap(), before);
        assert_eq!(manifest_lines(sync.path()).len(), 2);
    }

    #[test]
    fn different_expiry_retry_keeps_both_dates_without_another_press() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let name = "orchard.pdf";
        let pass =
            |expiry, saved| expiry_pass(downloads.path(), sync.path(), state.path(), expiry, saved);
        let first = "Expiry : ~6/3/2027";
        let second = "Expiry : ~6/4/2027";
        let copy = "orchard (1).pdf";
        let (saved, calls) = pass(first, name);
        assert_eq!(saved.captured, 1);
        assert_eq!(calls, ["scroll", "list", "save:0"]);

        // The second download lands but the manifest cannot be appended.
        let manifest = sync.path().join("media/captured.jsonl");
        let backup = sync.path().join("first.jsonl");
        fs::rename(&manifest, &backup).unwrap();
        fs::create_dir(&manifest).unwrap();
        let (failed, calls) = pass(second, copy);
        assert_eq!(calls, ["scroll", "list", "save:0"]);
        assert_eq!((failed.captured, failed.failed), (0, 1));
        assert!(
            failed
                .errors
                .iter()
                .any(|error| error.contains("manifest line for")),
            "{:?}",
            failed.errors
        );
        let ring = FileRing::load(state.path());
        let pending = ring.pending_for("Orchard");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expiry.as_deref(), Some("2027-06-04"));
        assert!(ring.path_claimed(&downloads.path().join(name)));

        fs::remove_dir(&manifest).unwrap();
        fs::rename(&backup, &manifest).unwrap();
        let (retried, calls) = pass(second, copy);
        assert_eq!(calls, ["scroll", "list"]);
        assert_eq!(retried.captured, 1, "{:?}", retried.errors);
        assert!(FileRing::load(state.path())
            .pending_for("Orchard")
            .is_empty());
        assert_eq!(pass(first, name).1, ["scroll", "list"]);
        assert_eq!(pass(second, copy).1, ["scroll", "list"]);
        let entries = manifest_values(sync.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["expiry"], "2027-06-03");
        assert_eq!(entries[1]["expiry"], "2027-06-04");
        for (entry, file) in entries.iter().zip([name, copy]) {
            assert_eq!(
                entry["saved_path"],
                downloads.path().join(file).display().to_string()
            );
        }
    }

    #[test]
    fn different_expiry_preserves_an_earlier_pending_press_and_its_alias() {
        let name = "orchard.pdf";
        let key = file_key("", None, Some("1:00 PM"), name, "1.0KB");
        let mut ring = FileRing::default();
        ring.add_pending("", pending_entry(&key, name, 1024, &now_local_string()));
        let first_alias = ring.pending_aliases[&key].clone();
        let rows = parse_rows(&[
            row(
                0,
                true,
                &[name, "Expiry : ~6/4/2027", "Size: 1.0KB", "1:00 PM"],
            ),
            row(
                1,
                true,
                &[name, "Expiry : ~6/3/2027", "Size: 1.0KB", "1:01 PM"],
            ),
        ]);
        let pass = ring.match_pass("", rows.clone());
        assert!(!pass[0].3 && pass[1].3);
        assert_ne!(pass[0].1, key);
        let mut added = pending_entry(&pass[0].1, name, 1024, &now_local_string());
        added.expiry = Some("2027-06-04".into());
        ring.pending_aliases
            .insert(added.key.clone(), pass[0].2.clone().unwrap());
        ring.add_pending("", added);
        assert_eq!(ring.pending_for("").len(), 2);
        assert_eq!(ring.pending_aliases[&key], first_alias);
        assert!(ring.match_pass("", rows).iter().all(|row| row.3));
    }

    #[test]
    fn legacy_only_match_leaves_the_identical_stable_file_available() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let name = "garden.pdf";
        let key = |time| file_key("", None, Some(time), name, "1.0KB");
        let stable = stable_key("", name, "1.0KB", "2027-06-03");
        let mut ring = FileRing::load(state.path());
        // The first file originally had no expiry. Only the second has
        // both keys, and its displayed time changes on the next open.
        ring.settle("", &key("1:00 PM"), None);
        ring.settle("", &key("1:01 PM"), Some(&stable));
        ring.persist().unwrap();

        let rows = ["1:00 PM", "1:02 PM"]
            .into_iter()
            .enumerate()
            .map(|(i, time)| {
                row(
                    i as u32,
                    true,
                    &[name, "Expiry : ~6/3/2027", "Size: 1.0KB", time],
                )
            })
            .collect();
        let ui = FakeUi::new(downloads.path(), rows).with_save(1, name, 1024);
        let report = capture_room(
            &ui,
            &mut FileRing::load(state.path()),
            &files_config(downloads.path()),
            "",
            "",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(ui.calls(), ["scroll", "list"]);
        assert_eq!((report.skipped, report.captured), (2, 0));
        assert!(manifest_lines(sync.path()).is_empty());
    }

    #[test]
    fn reused_title_keeps_both_rooms_owners_across_a_failed_write_and_retry() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dir = state.path();
        let snapshot = dir.join("files.json");
        let name = "garden.pdf";
        let alias = stable_key("Orchard", name, "1.0KB", "2027-06-03");
        let key = |time| file_key("Orchard", None, Some(time), name, "1.0KB");
        let mut ring = FileRing::load(dir);
        ring.settle("Orchard", &key("1:00 PM"), Some(&alias));
        ring.persist().unwrap();
        fs::write(&snapshot, renamed_files(dir, "Orchard", "River").unwrap()).unwrap();

        // A different room now has the former title. Both rooms hash the
        // same origin, but their first occurrences belong to different rows.
        let mut ring = FileRing::load(dir);
        ring.settle("Orchard", &key("1:01 PM"), Some(&alias));
        ring.persist().unwrap();
        let mut ring = FileRing::load(dir);
        assert_eq!(ring.stable_owners["River"][&alias], key("1:00 PM"));
        assert_eq!(ring.stable_owners["Orchard"][&alias], key("1:01 PM"));
        let cycle = |ring: &mut FileRing| {
            let rows = ["1:00 PM", "1:02 PM"]
                .into_iter()
                .enumerate()
                .map(|(i, time)| {
                    row(
                        i as u32,
                        true,
                        &[name, "Expiry : ~6/3/2027", "Size: 1.0KB", time],
                    )
                })
                .collect();
            let ui = FakeUi::new(downloads.path(), rows).with_save(1, name, 1024);
            let report = capture_room(
                &ui,
                ring,
                &files_config(downloads.path()),
                "River",
                "river",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            (ui.calls(), report)
        };

        // Fail the ring replacement after the new file lands. A retry of
        // the write and a restart must not press Save a second time.
        let backup = dir.join("before.json");
        fs::rename(&snapshot, &backup).unwrap();
        fs::create_dir(&snapshot).unwrap();
        let (calls, report) = cycle(&mut ring);
        assert_eq!(calls, ["scroll", "list", "save:1"]);
        assert_eq!((report.skipped, report.captured), (1, 1));
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("cannot persist file ring")));
        fs::remove_dir(&snapshot).unwrap();
        fs::rename(&backup, &snapshot).unwrap();
        ring.persist().unwrap();
        for _ in 0..2 {
            let (calls, report) = cycle(&mut FileRing::load(dir));
            assert_eq!(calls, ["scroll", "list"]);
            assert_eq!((report.skipped, report.captured), (2, 0));
            assert!(report.errors.is_empty());
        }
        assert_eq!(manifest_lines(sync.path()).len(), 1);

        // Evicting the alias in one room must leave the other intact.
        for n in 0..FILE_RING_CAPACITY {
            ring.record("Orchard", &format!("v2:{n}"));
        }
        assert!(!ring.stable_owners["Orchard"].contains_key(&alias));
        assert_eq!(ring.stable_owners["River"][&alias], key("1:00 PM"));
    }

    #[test]
    fn one_stable_occurrence_cannot_hide_a_genuinely_new_file() {
        let name = "garden.pdf";
        let legacy = file_key("", None, Some("1:01 PM"), name, "1.0KB");
        let alias = stable_key("", name, "1.0KB", "2027-06-03");
        let rows = |time| {
            parse_rows(&[
                row(
                    0,
                    true,
                    &[name, "Expiry : ~6/3/2027", "Size: 1.0KB", "1:02 PM"],
                ),
                row(1, true, &[name, "Expiry : ~6/3/2027", "Size: 1.0KB", time]),
            ])
        };
        let check = |ring: &FileRing| {
            let pass = ring.match_pass("", rows("1:01 PM"));
            assert!(!pass[0].3 && pass[1].3);
            assert_eq!(pass[0].2, Some(format!("{alias}#2")));
        };
        let mut ring = FileRing::default();
        ring.add_pending("", pending_entry(&legacy, name, 1024, &now_local_string()));
        check(&ring);
        ring.record("", &file_key("", None, Some("1:00 PM"), name, "1.0KB"));
        assert!(ring.match_pass("", rows("1:00 PM")).iter().all(|r| r.3));
        ring.settle("", &legacy, None);
        check(&ring);
        assert!(ring.match_pass("", rows("1:00 PM")).iter().all(|r| r.3));
        // Before owner links, this pair of keys could be one capture.
        ring.stable_owners.clear();
        check(&ring);

        // A pending press without an expiry cannot own even an old,
        // unlinked stable entry. Its file has not settled yet.
        let mut pending = FileRing::default();
        let mut entry = pending_entry(&legacy, name, 1024, &now_local_string());
        entry.expiry = None;
        pending.add_pending("", entry);
        pending.record("", &alias);
        assert!(pending.match_pass("", rows("1:01 PM")).iter().all(|r| r.3));
    }

    #[test]
    fn migration_reserves_the_seed_for_the_later_legacy_match() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let name = &verified_rows()[0].texts[1];
        let cfg = files_config(downloads.path());
        let pass = |both: bool| {
            let rows = (if both { 0..2 } else { 1..2 })
                .map(|i| {
                    row(
                        i,
                        true,
                        &[
                            name,
                            "Expiry : ~6/3/2027",
                            "Size: 1.0KB",
                            &format!("1:0{i} PM"),
                        ],
                    )
                })
                .collect();
            let ui = FakeUi::new(downloads.path(), rows)
                .with_save(1, name, 1024)
                .with_save(0, &name.replace(".pdf", " (1).pdf"), 1024);
            let report = capture_room(
                &ui,
                &mut FileRing::load(state.path()),
                &cfg,
                "",
                "",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert!(report.errors.is_empty());
            ui.calls()
        };
        assert_eq!(pass(false), ["scroll", "list", "save:1"]);
        let mut old = FileRing::load(state.path());
        old.stable.clear();
        old.seeded = false;
        old.persist().unwrap();
        assert_eq!(pass(true), ["scroll", "list", "save:0"]);
        assert_eq!(pass(true), ["scroll", "list"]);
        assert_eq!(FileRing::load(state.path()).stable[""].len(), 2);
    }

    #[test]
    fn migration_refuses_unreadable_manifest_and_finishes_if_absent() {
        let sync = TempDir::new().unwrap();
        let downloads = TempDir::new().unwrap();
        let mut ring = FileRing::default();
        let manifest = sync.path().join("media/captured.jsonl");
        fs::create_dir_all(&manifest).unwrap();
        let ui = FakeUi::new(downloads.path(), vec![verified_rows()[0].clone()]);
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "",
            "",
            sync.path(),
            Date::MIN,
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(ui.calls(), ["scroll", "list"]);
        assert!(!report.errors.is_empty() && !ring.seeded);
        fs::remove_dir(manifest).unwrap();
        ring.seed(sync.path(), today()).unwrap();
        assert!(ring.seeded);
    }

    #[test]
    fn migrated_pending_keys_use_unique_ordinals() {
        let mut ring = FileRing::default();
        let name = &verified_rows()[0].texts[1];
        let base = stable_key("", name, "1.0KB", "2027-06-03");
        for key in ["a", "b"] {
            ring.add_pending("", pending_entry(key, name, 1024, &now_local_string()));
        }
        assert!(ring.contains("", &format!("{base}#2")));
        ring.settle("", "a", None);
        ring.settle("", "b", None);
        assert_eq!(ring.stable[""].len(), 2);

        let mut mixed = FileRing::default();
        mixed.add_pending("", pending_entry("c", name, 1024, &now_local_string()));
        mixed.record("", &base);
        let sync = TempDir::new().unwrap();
        mixed.seed(sync.path(), today()).unwrap();
        assert!(mixed.contains("", &format!("{base}#2")));
    }

    #[test]
    fn legacy_migration_counts_each_night_separately_and_keeps_the_next_copy_new() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let name = &verified_rows()[0].texts[1];
        let legacy = file_key("", None, None, name, "1.0KB");
        fs::write(
            state.path().join("files.json"),
            serde_json::json!({"rings":{"":[legacy]}}).to_string(),
        )
        .unwrap();
        let mut ring = FileRing::load(state.path());
        let mut entry = Captured {
            schema: MANIFEST_SCHEMA.into(),
            chat: String::new(),
            room_slug: String::new(),
            sender: None,
            name: name.replace(' ', "   ").nfd().collect(),
            size_label: "1.0KB".into(),
            size_bytes: Some(1024),
            expiry: Some("2027-06-03".into()),
            time_raw: None,
            saved_path: downloads.path().display().to_string(),
            captured_at: String::new(),
            adopted: false,
            message_id: None,
        };
        for day in [1, 1, 2] {
            entry.captured_at = format!("2026-09-0{day}T03:00:00+09:00");
            append_manifest(sync.path(), &entry).unwrap();
        }
        let mut sparse = FileRing::default();
        let original = file_key("", None, None, &entry.name, &entry.size_label);
        sparse.record("", &format!("{original}#2"));
        sparse
            .seed_lines(&serde_json::to_vec(&entry).unwrap()[..], today())
            .unwrap();
        let stable = stable_key("", name, "1.0KB", "2027-06-03");
        assert!(!sparse.contains("", &stable));
        assert!(sparse.contains("", &format!("{stable}#2")));

        // Only the second of two legacy occurrences had an expiry.
        let mut mixed = FileRing::default();
        mixed.record("", &original);
        mixed.record("", &format!("{original}#2"));
        let with_expiry = serde_json::to_string(&entry).unwrap();
        entry.expiry = None;
        let without_expiry = serde_json::to_string(&entry).unwrap();
        let lines = format!("{without_expiry}\n{with_expiry}\n");
        mixed.seed_lines(lines.as_bytes(), today()).unwrap();
        assert_eq!(mixed.stable_owners[""][&stable], format!("{original}#2"));

        entry.expiry = Some("2026-09-01".into());
        append_manifest(sync.path(), &entry).unwrap();
        entry.expiry = None;
        append_manifest(sync.path(), &entry).unwrap();
        ring.seed(sync.path(), today()).unwrap();
        let mut ring = FileRing::load(state.path());
        ring.seed(sync.path(), today()).unwrap();
        assert_eq!(ring.stable[""].len(), 2);
        assert!(ring.contains("", &legacy));

        let rows = (0..3)
            .map(|i| {
                row(
                    i,
                    true,
                    &[
                        name,
                        "Expiry : ~6/3/2027",
                        "Size: 1.0KB",
                        &format!("1:0{i} PM"),
                    ],
                )
            })
            .collect();
        let ui = FakeUi::new(downloads.path(), rows).with_save(2, name, 1024);
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "",
            "",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!((report.skipped, report.captured), (2, 1));
        assert_eq!(ui.calls(), ["scroll", "list", "save:2"]);
    }

    #[test]
    fn legacy_pending_aliases_follow_decline_drop_and_unknown_press() {
        let state = TempDir::new().unwrap();
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let name = &verified_rows()[0].texts[1];
        let base = stable_key("", name, "1.0KB", "2027-06-03");
        let mut ring = FileRing::load(state.path());
        for (key, reason) in [
            ("k", Some(AWAITING_CONFIRMATION)),
            ("k#2", None),
            ("k#3", Some(AWAITING_PRESS_UNKNOWN)),
        ] {
            let mut entry = pending_entry(key, name, 1024, "2020-01-01T00:00:00+09:00");
            entry.awaiting = reason.map(str::to_owned);
            ring.add_pending("", entry);
        }
        ring.pending_aliases.clear(); // simulate a state written before stable keys
        ring.persist().unwrap();
        let mut ring = FileRing::load(state.path());
        assert!(ring.contains("", &format!("{base}#2")));
        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());
        assert_eq!(
            (report.declined, report.expired, report.still_pending),
            (1, 1, 1)
        );
        assert!(ring.contains("", &base) && ring.contains("", "k"));
        assert!(!ring.contains("", &format!("{base}#2")));
        assert!(ring.contains("", &format!("{base}#3")));
        assert!(!ring.room_settled(""));
    }

    #[test]
    fn aliases_do_not_displace_legacy_history() {
        let mut ring = FileRing::default();
        for n in 0..FILE_RING_CAPACITY {
            ring.settle("", &n.to_string(), Some(&format!("v2:{n}")));
        }
        assert!(ring.contains("", "0") && ring.contains("", "v2:0"));
        ring.record("", "next");
        ring.record("", "v2:next");
        assert!(!ring.contains("", "0") && !ring.contains("", "v2:0"));
        assert!(!ring.stable_owners[""].contains_key("v2:0"));
    }

    #[test]
    fn pass_counts_even_empty_listings_and_only_reveals_known_buttons() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let ui = FakeUi::new(downloads.path(), vec![]);
        let report = capture_room(
            &ui,
            &mut FileRing::default(),
            &files_config(downloads.path()),
            "",
            "",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(
            report.notes,
            ["listed=0 already=0 expired=0 too_big=0 capped=0 no_save=0"]
        );
        let mut counts = PassCounts::default();
        let raw = r#"{"index":0,"texts":["Size: 1KB","Expiry : ~6/3/2027"],"buttons":["Save As","private","Open","Show in Finder","private"]}
{"index":1,"texts":["Size: 1KB"],"buttons":["저장"]}
{"index":2,"texts":["Size: L","Expiry : ~6/3/2027"]}
{"index":3,"texts":["~6/3/2027"]}"#;
        let rows = parse_helper_rows(raw, &mut counts.labels);
        assert!(counts.listed_files(&rows).is_empty());
        assert_eq!(counts.finish(CaptureReport::default()).notes,
            ["listed=0 already=0 expired=0 too_big=0 capped=0 no_save=1 button=Open button=Save As button=Show in Finder button=unknown"]);
    }

    fn incomplete_row_errors(raw: &str) -> Vec<String> {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let rows = parse_helper_rows(raw, &mut BTreeSet::new());
        assert_eq!(rows.len(), raw.lines().count());
        assert!(parse_rows(&rows).is_empty());
        let ui = FakeUi::new(downloads.path(), rows);
        let report = capture_room(
            &ui,
            &mut FileRing::default(),
            &files_config(downloads.path()),
            "Sample",
            "sample",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(ui.calls(), ["scroll", "list"]);
        assert!(!report.complete());
        assert_eq!(report.skipped as usize, report.errors.len());
        report.errors
    }

    #[test]
    fn incomplete_row_reports_each_check_and_only_the_readable_evidence() {
        for reason in [
            "request_failed",
            "attribute_failed",
            "missing_role",
            "invalid_children",
            "depth_limit",
            "row_children_request_failed",
            "row_children_attribute_failed",
            "row_children_invalid",
        ] {
            let raw = serde_json::json!({
                "index": 7, "complete": false, "has_save": false,
                "texts": ["private-body"], "buttons": ["private-button"],
                "incomplete": {"reason": reason}
            });
            assert_eq!(incomplete_row_errors(&raw.to_string()), [format!(
                "Sample: row 7 skipped (incomplete row) reason={reason} save=no file_details=no. Check the file in the room and collect again"
            )]);
        }

        let errors = incomplete_row_errors(
            r#"{"index":0,"complete":false,"has_save":true,"buttons":["Save"],"texts":["private.pdf","Size: 4 B","Expiry : ~1/1/2099"],"incomplete":{"reason":"attribute_failed","role":"AXTextArea","attribute":"AXDescription","error":"cannot complete"}}
{"index":1,"complete":false,"texts":["private.pdf","Size: 4 B","Expiry : ~1/1/2099"],"incomplete":{"reason":"row_children_attribute_failed","role":"AXRow","attribute":"AXChildren","error":"invalid element"}}
{"index":2,"complete":false,"has_save":true,"texts":["private.pdf","Size: 4 B"],"incomplete":{"reason":"missing_role","attribute":"AXRole"}}"#,
        );
        assert_eq!(errors.len(), 3);
        assert!(errors[0].contains("reason=attribute_failed role=AXTextArea attribute=AXDescription error=cannot complete save=yes file_details=yes"));
        assert!(errors[1].contains("reason=row_children_attribute_failed role=AXRow attribute=AXChildren error=invalid element save=no file_details=yes"));
        assert!(errors[2].contains("reason=missing_role attribute=AXRole save=yes file_details=no"));
        assert!(!errors.join(" ").contains("private"));
    }

    #[test]
    fn incomplete_row_legacy_and_save_flag_mismatch_stay_distinct() {
        let errors = incomplete_row_errors(
            r#"{"index":1,"complete":false,"texts":[]}
{"index":2,"buttons":["Save"],"has_save":false}
{"index":3,"complete":false,"buttons":["Save","Save"],"has_save":true,"incomplete":{"reason":"depth_limit"}}"#,
        );
        assert_eq!(errors.len(), 3);
        assert!(errors[0].contains("skipped (incomplete row) save=no file_details=no"));
        assert!(errors[1].contains(
            "skipped (incomplete row) reason=save_flag_mismatch save=yes file_details=no"
        ));
        assert!(errors[2].contains(
            "skipped (multiple Save buttons) reason=depth_limit save=yes file_details=no"
        ));
        // Diagnostic data alone never changes eligibility.
        let rows = parse_helper_rows(
            r#"{"index":4,"complete":true,"has_save":true,"buttons":["Save"],"texts":["sample.pdf","Size: 4 B"],"incomplete":{"reason":"depth_limit"}}"#,
            &mut BTreeSet::new(),
        );
        assert_eq!(parse_rows(&rows).len(), 1);
    }

    #[test]
    fn incomplete_row_never_echoes_untrusted_fields_or_drops_the_error() {
        for detail in [
            serde_json::json!({"reason":"private\nmessage", "role":"AXPrivate", "error":"private.pdf"}),
            serde_json::json!({"reason":"private".repeat(512)}),
            serde_json::json!({"reason":"attribute_failed","attribute":"AXValue\nprivate","role":"AXPrivate","error":"private".repeat(512),"extra":"private"}),
            serde_json::json!({"reason":["private"],"role":42}),
            serde_json::json!("private"),
        ] {
            let raw = serde_json::json!({"index":2,"complete":false,"incomplete":detail});
            let errors = incomplete_row_errors(&raw.to_string());
            assert_eq!(errors.len(), 1);
            let line = &errors[0];
            assert!(line.contains("skipped (incomplete row)"));
            assert!(line.contains("save=no file_details=no"));
            assert_eq!(line.lines().count(), 1);
            assert!(!line.to_lowercase().contains("private"));
        }
    }

    #[test]
    fn incomplete_row_changed_diagnostics_do_not_count_a_second_skip() {
        let errors = incomplete_row_errors(
            r#"{"index":1,"complete":false,"incomplete":{"reason":"missing_role"}}
{"index":1,"complete":false,"has_save":true,"incomplete":{"reason":"depth_limit"}}"#,
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("reason=missing_role save=no"));
    }

    #[test]
    fn incomplete_row_malformed_diagnostic_cannot_hide_a_skip() {
        let nested = format!("{}0{}", "[".repeat(140), "]".repeat(140));
        let raw = format!(
            r#"{{"index":0,"complete":false,"incomplete":{} }}
{{"index":1,"complete":false,"incomplete":null,"incomplete":null}}"#,
            nested
        );
        let errors = incomplete_row_errors(&raw);
        assert_eq!(errors.len(), 2);
        assert!(errors
            .iter()
            .all(|e| e.contains("skipped (incomplete row) save=no file_details=no")));
    }

    #[test]
    fn childless_final_row_leaves_the_file_pass_complete() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let rows = parse_helper_rows(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"buttons":["Save"],"has_save":true,"complete":true}
{"index":1,"texts":["sprout.pdf","Size: 4 B"],"buttons":["Save"],"has_save":true,"complete":true}
{"index":2,"texts":[],"buttons":[],"has_save":false,"complete":true}"#,
            &mut BTreeSet::new(),
        );
        assert_eq!(rows.len(), 3);
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "leaf.pdf", 4)
            .with_save(1, "sprout.pdf", 4);
        let report = capture_room(
            &ui,
            &mut FileRing::default(),
            &files_config(downloads.path()),
            "Garden",
            "garden",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.captured, 2);
        assert_eq!(manifest_lines(sync.path()).len(), 2);
        assert_eq!(ui.calls(), ["scroll", "list", "save:0", "save:1"]);
    }

    #[test]
    fn moving_window_does_not_repress_a_saved_occurrence() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let cfg = files_config(downloads.path());
        let name = &verified_rows()[0].texts[1];
        let pass = |night: i64, copies: u32| {
            let mut rows = Vec::new();
            for index in 0..copies {
                rows.push(row(
                    index,
                    true,
                    &[
                        &format!("s{night}"),
                        name,
                        "Expiry : ~6/3/2027",
                        "Size: 1.0KB",
                        &format!("1:0{night} PM"),
                    ],
                ));
                rows.push(row(index + copies, false, &[]));
            }
            rows.resize(crate::config::MAX_READ_LIMIT as usize, row(999, false, &[]));
            rows.rotate_right(night as usize);
            let ui = FakeUi::new(downloads.path(), rows)
                .with_save(0, name, 1024)
                .with_save(1, &name.replace(".pdf", " (1).pdf"), 1024);
            let report = capture_room(
                &ui,
                &mut FileRing::load(state.path()),
                &cfg,
                "",
                "",
                sync.path(),
                today() + jiff::Span::new().days(night),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert!(report.errors.is_empty());
            (
                report.captured,
                ui.calls().iter().filter(|c| c.starts_with("save:")).count(),
            )
        };
        assert_eq!(pass(0, 1), (1, 1));
        assert_eq!(pass(1, 2), (1, 1));
        assert_eq!(pass(2, 2), (0, 0));
        assert_eq!(pass(3, 1), (0, 0));
        assert_eq!(manifest_lines(sync.path()).len(), 2);
    }

    #[test]
    fn capture_room_saves_new_files_and_writes_the_manifest() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &[
                    "박다온 ABC-HI",
                    "보고서.hwp",
                    "Expiry : ~6/3/2027",
                    "Size: 1.0KB",
                ],
            ),
            row(
                1,
                true,
                &["계획서.pdf", "Expiry : ~6/3/2027", "Size: 2.0KB"],
            ),
            row(2, false, &["3:13 PM"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "보고서.hwp", 1024)
            .with_save(1, "계획서.pdf", 2048);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "가을 텃밭 가꾸기",
            "autumn-garden",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed), (2, 0));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(ring.ring_len("가을 텃밭 가꾸기"), 2);
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(first["schema"], MANIFEST_SCHEMA);
        assert_eq!(first["chat"], "가을 텃밭 가꾸기");
        assert_eq!(first["room_slug"], "autumn-garden");
        assert_eq!(first["sender"], "박다온 ABC-HI");
        assert_eq!(first["name"], "보고서.hwp");
        assert_eq!(first["size_label"], "1.0KB");
        assert_eq!(first["size_bytes"], 1024);
        assert_eq!(first["expiry"], "2027-06-03");
        assert_eq!(first["time_raw"], "3:13 PM");
        assert_eq!(
            first["saved_path"],
            downloads.path().join("보고서.hwp").display().to_string()
        );
        // Sender carried forward onto the second bubble.
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(second["sender"], "박다온 ABC-HI");
        // Closing the window is the poller's job now, in one place for every
        // outcome; the pass itself never closes.
        assert!(!ui.calls().contains(&"close".to_string()));
    }

    #[test]
    fn capture_room_skips_expired_captured_and_oversized_rows() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "만료.pdf", "Expiry : ~6/3/2026", "Size: 1.0KB"],
            ),
            row(
                1,
                true,
                &[
                    "박다온",
                    "이미받음.pdf",
                    "Expiry : ~6/3/2027",
                    "Size: 1.0KB",
                ],
            ),
            row(
                2,
                true,
                &[
                    "박다온",
                    "큰파일.zip",
                    "Expiry : ~6/3/2027",
                    "Size: 900.0MB",
                ],
            ),
        ];
        let ui = FakeUi::new(downloads.path(), rows);
        let mut ring = FileRing::load(state.path());
        ring.record(
            "방",
            &file_key("방", Some("박다온"), None, "이미받음.pdf", "1.0KB"),
        );

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(
            report,
            CaptureReport {
                expired_rows: vec![("만료.pdf".into(), None)],
                captured: 0,
                failed: 0,
                skipped: 3,
                pending: 0,
                scroll_failed: false,
                awaiting: 0,
                confirmed: 0,
                keep_windows: false,
                dialog_refusals: 0,
                stopped: false,
                capped: 0,
                deferred: None,
                state_unsaved: None,
                errors: Vec::new(),
                notes: vec!["listed=3 already=1 expired=1 too_big=1 capped=0 no_save=0".into()]
            }
        );
        assert!(!ui.calls().iter().any(|call| call.starts_with("save:")));
        assert!(manifest_lines(sync.path()).is_empty());
    }

    #[test]
    fn capture_room_reports_a_failed_save_without_closing_the_window() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let mut ui = FakeUi::new(downloads.path(), rows);
        ui.save_fails = true;
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed), (0, 1));
        assert_eq!(report.errors.len(), 1);
        assert!(
            report.errors[0].contains("press Save"),
            "{:?}",
            report.errors
        );
        assert_eq!(ring.ring_len("방"), 0);
        assert!(!ui.calls().contains(&"close".to_string()));
    }

    #[test]
    fn capture_room_reports_a_missing_download_dir() {
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let ui = FakeUi::new(Path::new("/nonexistent"), Vec::new());
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &FilesConfig::default(),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(report.captured, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(
            report.errors[0].contains("download_dir"),
            "{:?}",
            report.errors
        );
        assert!(ui.calls().is_empty());
    }

    #[test]
    fn unavailable_file_storage_stops_before_any_file_ui_call() {
        let temp = TempDir::new().unwrap();
        let downloads = temp.path().join("downloads");
        let ui = FakeUi::new(&downloads, vec![verified_rows()[0].clone()]);
        for cause in ["download folder", RECEIPTS, "files.json"] {
            if cause != "download folder" {
                fs::create_dir_all(&downloads).unwrap();
                fs::create_dir(temp.path().join(cause)).unwrap();
            }
            let mut ring = FileRing::load(temp.path());
            let report = capture_room(
                &ui,
                &mut ring,
                &files_config(&downloads),
                "Garden",
                "garden",
                temp.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert!(
                report
                    .deferred
                    .as_deref()
                    .is_some_and(|e| e.contains(cause)),
                "{report:?}"
            );
            assert!(ui.calls().is_empty(), "{cause}");
            if cause != "download folder" {
                fs::remove_dir(temp.path().join(cause)).unwrap();
            }
        }
    }

    #[test]
    fn capture_room_honors_the_per_cycle_limit() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "a.pdf", 1024)
            .with_save(1, "b.pdf", 1024);
        let mut ring = FileRing::load(state.path());
        let cfg = FilesConfig {
            per_cycle_limit: 1,
            ..files_config(downloads.path())
        };

        let report = capture_room(
            &ui,
            &mut ring,
            &cfg,
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.skipped), (1, 1));
        assert!(ring.stable.is_empty());
        assert!(report.notes.last().unwrap().contains("capped=1"));
        assert_eq!(manifest_lines(sync.path()).len(), 1);
    }

    #[test]
    fn capture_room_does_not_record_when_the_manifest_write_fails() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        // A file standing where `media/` needs to be a directory makes
        // `append_manifest`'s create_dir_all fail without touching real
        // filesystem permissions.
        fs::write(sync.path().join("media"), "not a directory").unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서.hwp", 1024);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed), (0, 1));
        assert!(
            report.errors.iter().any(|err| err.contains("manifest")),
            "{:?}",
            report.errors
        );
        let key = file_key("방", Some("박다온"), None, "보고서.hwp", "1.0KB");
        // Not captured, but still parked: reconcile_pending retries the
        // manifest line on the next cycle instead of losing the file.
        assert_eq!(ring.ring_len("방"), 0);
        assert_eq!(ring.pending_for("방").len(), 1);
        assert_eq!(ring.pending_for("방")[0].key, key);
        fs::remove_file(sync.path().join("media")).unwrap();
        let mut reloaded = FileRing::load(state.path());
        let alias = reloaded.pending_aliases[&key].clone();
        let report = reconcile_pending(&mut reloaded, downloads.path(), sync.path(), today());
        assert_eq!(report.promoted, 1);
        assert!(reloaded.pending_aliases.is_empty());
        assert!(reloaded.stable.values().flatten().any(|k| k == &alias));
        assert_eq!(manifest_lines(sync.path()).len(), 1);
    }

    #[test]
    fn capture_room_captures_repeated_identical_attachments_separately() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        // Two rows with identical sender, name and size, separated by a
        // plain text row: a real duplicate send, not the same bubble's
        // nested row reported twice (that case collapses to one — see
        // `capture_room_collapses_a_nested_duplicate_row`). KakaoTalk
        // itself would save the second one under its own "(1)" name.
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
            row(1, false, &["확인 부탁드립니다"]),
            row(
                2,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "보고서.hwp", 1024)
            .with_save(2, "보고서 (1).hwp", 1024);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(
            (report.captured, report.failed),
            (2, 0),
            "{:?}",
            report.errors
        );
        assert_eq!(
            ui.calls()
                .iter()
                .filter(|call| call.starts_with("save:"))
                .count(),
            2
        );
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 2);
        assert_eq!(ring.ring_len("방"), 2);
        let base_key = file_key("방", Some("박다온"), None, "보고서.hwp", "1.0KB");
        assert!(ring.contains("방", &base_key));
        assert!(ring.contains("방", &format!("{base_key}#2")));
    }

    #[test]
    fn capture_room_collapses_a_nested_duplicate_row() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        // An outer AXRow and its Save-owning inner AXRow reporting the same
        // file bubble twice, with identical texts and both has_save — the
        // nested-row artifact SystemEventsUi's own text/button walk avoids,
        // guarded here too. Adjacent, unlike the two-real-attachments case.
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
            row(
                1,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
        ];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서.hwp", 1024);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(
            (report.captured, report.failed),
            (1, 0),
            "{:?}",
            report.errors
        );
        assert_eq!(
            ui.calls()
                .iter()
                .filter(|call| call.starts_with("save:"))
                .count(),
            1
        );
        assert_eq!(manifest_lines(sync.path()).len(), 1);
        assert_eq!(ring.ring_len("방"), 1);
        let base_key = file_key("방", Some("박다온"), None, "보고서.hwp", "1.0KB");
        assert!(ring.contains("방", &base_key));
        assert!(!ring.contains("방", &format!("{base_key}#2")));
    }

    // -----------------------------------------------------------------
    // one listing

    /// The listing holds every loaded row, near the bottom or far above it,
    /// so the pass lists once, handles each file in it and never pages: a
    /// page-up that loaded older history would relist handled rows as `#2`.
    #[test]
    fn capture_room_lists_the_loaded_rows_once_and_never_pages() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &[
                    "Hana Seo",
                    "minutes.pdf",
                    "Expiry : ~6/3/2027",
                    "Size: 2.0KB",
                ],
            ),
            row(1, false, &["See you at the gate at nine"]),
            row(2, false, &["3:13 PM"]),
            row(
                3,
                true,
                &[
                    "Hana Seo",
                    "agenda.pdf",
                    "Expiry : ~6/3/2027",
                    "Size: 1.0KB",
                ],
            ),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "minutes.pdf", 2048)
            .with_save(3, "agenda.pdf", 1024);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "Garden Club",
            "garden-club",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(
            (report.captured, report.failed),
            (2, 0),
            "{:?}",
            report.errors
        );
        assert_eq!(ui.calls(), ["scroll", "list", "save:0", "save:3"]);
    }

    #[test]
    fn a_failed_scroll_is_flagged_and_the_rows_are_still_listed_once() {
        let state = tempfile::tempdir().unwrap();
        let sync = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let mut ui = FakeUi::new(downloads.path(), Vec::new());
        ui.scroll_error = Some("the transcript has no vertical scroll bar".to_string());
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "Garden Club",
            "garden-club",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert!(report.scroll_failed);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].starts_with("scroll Garden Club to bottom:"));
        assert_eq!(ui.calls(), ["scroll", "list"]);
    }

    // -----------------------------------------------------------------
    // should_stop / pause

    #[test]
    fn capture_room_stops_early_when_should_stop_flips_mid_room() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "a.pdf", 1024)
            .with_save(1, "b.pdf", 1024);
        let mut ring = FileRing::load(state.path());
        // False for the page check and the first Save-attempt check, true
        // from the second Save-attempt check onward: exactly one press.
        let calls = Cell::new(0u32);
        let should_stop = || {
            let n = calls.get();
            calls.set(n + 1);
            n >= 2
        };

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &should_stop,
            None,
        );

        assert_eq!(report.captured, 1);
        assert_eq!(
            ui.calls()
                .iter()
                .filter(|call| call.starts_with("save:"))
                .count(),
            1
        );
        assert!(!ui.calls().contains(&"close".to_string()));
    }

    #[test]
    fn capture_room_stops_and_counts_a_skip_when_the_room_budget_is_spent() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서.hwp", 1024);
        let mut ring = FileRing::load(state.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            // Already spent: the pass must stop before listing anything.
            Some(Instant::now()),
        );

        assert_eq!((report.captured, report.failed, report.skipped), (0, 0, 1));
        assert!(
            report.errors.iter().any(|err| err.contains("budget")),
            "{:?}",
            report.errors
        );
        assert!(!ui.calls().contains(&"list".to_string()));
    }

    #[test]
    fn file_ring_round_trips_claimed_paths() {
        let state = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        let target = state.path().join("fixture.txt");
        fs::write(&target, "example").unwrap();
        let path = target.as_path();
        assert!(!ring.path_claimed(path));
        ring.claim_path(path);
        assert!(ring.path_claimed(path));
        ring.save(state.path()).unwrap();

        let reloaded = FileRing::load(state.path());
        assert!(reloaded.path_claimed(path));

        // A files.json written before claimed paths existed still loads.
        fs::write(
            state.path().join("files.json"),
            r#"{"rings":{"방":["key"]}}"#,
        )
        .unwrap();
        let legacy = FileRing::load(state.path());
        assert!(!legacy.path_claimed(path));
    }

    // -----------------------------------------------------------------
    // pending / reconcile

    fn pending_entry(key: &str, name: &str, size: u64, pressed_at: &str) -> PendingFile {
        PendingFile {
            key: key.to_string(),
            slug: "bang".to_string(),
            sender: Some("박다온".to_string()),
            time_raw: Some("3:13 PM".to_string()),
            name: name.to_string(),
            size_bytes: Some(size),
            size_label: "1.0KB".to_string(),
            expiry: Some("2027-06-03".to_string()),
            pressed_at: pressed_at.to_string(),
            pressed_at_is_start: true,
            message_id: None,
            awaiting: None,
            dialog: None,
        }
    }

    fn now_local_string() -> String {
        state::fmt_time(&state::now_local())
    }

    #[test]
    fn capture_room_parks_a_press_whose_file_does_not_arrive() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "느린.pdf", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        // No `with_save`: the press is accepted but nothing lands within
        // QUICK_ARRIVAL — a download queued behind a bigger one.
        let ui = FakeUi::new(downloads.path(), rows);
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed, report.pending), (0, 0, 1));
        assert!(manifest_lines(sync.path()).is_empty());
        let key = file_key("방", Some("박다온"), None, "느린.pdf", "1.0KB");
        assert_eq!(ring.pending_for("방").len(), 1);
        assert_eq!(ring.pending_for("방")[0].key, key);
        assert_eq!(ring.pending_for("방")[0].name, "느린.pdf");
        assert_eq!(ring.pending_for("방")[0].slug, "bang");
        // Parked and on disk before capture_room returned: a relay killed
        // during the quick-arrival wait must not press this row again.
        let reloaded = FileRing::load(state_dir.path());
        assert_eq!(reloaded.pending_for("방").len(), 1);
        assert_eq!(reloaded.pending_for("방")[0].key, key);
        assert!(reloaded.pending_for("방")[0].pressed_at_is_start);
        // Pending counts as handled: the next pass must not press it again.
        assert!(ring.contains("방", &key));
        assert_eq!(ring.ring_len("방"), 0);
    }

    /// A press that shows a confirmation dialog is parked as pending,
    /// awaiting the operator, with no download wait; the pass presses nothing
    /// more and tells the caller to leave the window open.
    #[test]
    fn capture_room_leaves_a_save_dialog_to_the_operator_and_stops_the_pass() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &[
                    "박다온",
                    "확인필요.pdf",
                    "Expiry : ~6/3/2027",
                    "Size: 1.0KB",
                ],
            ),
            row(
                1,
                true,
                &["박다온", "다음.pdf", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
        ];
        let mut ui = FakeUi::new(downloads.path(), rows).with_save(1, "다음.pdf", 1024);
        ui.replies.insert(
            0,
            PressReply {
                dialog: Some(test_dialog()),
                snapshot: Some("/state/snapshots/dialog-1.json".to_string()),
                ..PressReply::default()
            },
        );
        let mut ring = FileRing::load(state_dir.path());

        let started = Instant::now();
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        // Nothing lands until the operator answers: waiting would cost
        // QUICK_ARRIVAL for nothing.
        assert!(started.elapsed() < QUICK_ARRIVAL);
        assert_eq!(
            (
                report.captured,
                report.failed,
                report.pending,
                report.awaiting
            ),
            (0, 0, 0, 1)
        );
        assert!(report.keep_windows);
        assert_eq!(ui.calls(), ["scroll", "list", "save:0"]);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains(
                "Save for \"확인필요.pdf\" in 방 opened a confirmation dialog \
                 (buttons: Download, Cancel); left for the operator; collected once it lands \
                 (snapshot /state/snapshots/dialog-1.json)"
            ),
            "{:?}",
            report.errors
        );
        assert!(manifest_lines(sync.path()).is_empty());
        // Parked on disk with the dialog, so the row is never pressed again.
        let reloaded = FileRing::load(state_dir.path());
        let entry = &reloaded.pending_for("방")[0];
        assert_eq!(entry.awaiting.as_deref(), Some(AWAITING_CONFIRMATION));
        assert_eq!(entry.dialog, Some(test_dialog()));
        assert!(ring.contains("방", &entry.key));
        assert_eq!(
            reloaded.awaiting_confirmation(),
            [state::AwaitingFile {
                room: "방".to_string(),
                name: "확인필요.pdf".to_string(),
                pressed_at: entry.pressed_at.clone(),
                awaiting: AWAITING_CONFIRMATION.to_string(),
            }]
        );
    }

    /// The non-friend download warning as observed in the English UI.
    pub(crate) fn warning_reply(confirmed: Option<bool>) -> PressReply {
        PressReply {
            dialog: Some(SaveDialog {
                owner: "sheet".to_string(),
                role: "AXSheet".to_string(),
                subrole: None,
                titled: false,
                texts: vec![
                    "This user is not on your friends list. Do you still want to download \
                     this file?"
                        .to_string(),
                ],
                buttons: vec!["Cancel".to_string(), "OK".to_string()],
            }),
            snapshot: Some("/state/snapshots/dialog-2.json".to_string()),
            confirmed,
            ..PressReply::default()
        }
    }

    /// A press whose warning the driver accepted (`confirmed: true`) is
    /// an ordinary press: parked without `awaiting`, linked to its message,
    /// given the quick-arrival wait, and the pass goes on to the next file;
    /// the room's windows close as usual.
    #[test]
    fn capture_room_treats_an_accepted_warning_as_an_ordinary_press() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "경고.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "다음.pdf", "Size: 1.0KB"]),
        ];
        // Row 0 does not land within QUICK_ARRIVAL; row 1 does.
        let mut ui = FakeUi::new(downloads.path(), rows).with_save(1, "다음.pdf", 1024);
        ui.replies.insert(0, warning_reply(Some(true)));
        let mut messages = MessageIndex::default();
        messages.add("경고.pdf", "msg-1", "3:13 PM", true);
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &messages,
            &|| false,
            None,
        );

        assert_eq!(
            (
                report.captured,
                report.failed,
                report.pending,
                report.awaiting,
                report.confirmed
            ),
            (1, 0, 1, 0, 1)
        );
        assert!(!report.keep_windows);
        assert_eq!(ui.calls(), ["scroll", "list", "save:0", "save:1"]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            report.notes[..1],
            ["Save for \"경고.pdf\" in 방: accepted the non-friend download warning"]
        );
        assert_eq!(manifest_lines(sync.path()).len(), 1);
        let reloaded = FileRing::load(state_dir.path());
        let entry = &reloaded.pending_for("방")[0];
        assert_eq!(entry.name, "경고.pdf");
        assert_eq!(
            (entry.awaiting.as_deref(), entry.dialog.as_ref()),
            (None, None)
        );
        assert_eq!(entry.message_id.as_deref(), Some("msg-1"));
        assert!(!reloaded.has_awaiting());
        assert!(reloaded.awaiting_confirmation().is_empty());
    }

    /// A warning not confirmed gone after `OK` (`confirmed: false`) or a reply
    /// from a driver without the acceptance (no `confirmed`) keeps the
    /// awaiting path: parked for the operator, the pass stops, windows kept.
    #[test]
    fn capture_room_leaves_a_warning_that_stayed_to_the_operator() {
        for confirmed in [Some(false), None] {
            let downloads = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let state_dir = TempDir::new().unwrap();
            let rows = vec![
                row(0, true, &["박다온", "경고.pdf", "Size: 1.0KB"]),
                row(1, true, &["박다온", "다음.pdf", "Size: 1.0KB"]),
            ];
            let mut ui = FakeUi::new(downloads.path(), rows).with_save(1, "다음.pdf", 1024);
            ui.replies.insert(0, warning_reply(confirmed));
            let mut ring = FileRing::load(state_dir.path());

            let report = capture_room(
                &ui,
                &mut ring,
                &files_config(downloads.path()),
                "방",
                "bang",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );

            assert_eq!(
                (report.pending, report.awaiting, report.confirmed),
                (0, 1, 0),
                "{confirmed:?}"
            );
            assert!(report.keep_windows, "{confirmed:?}");
            assert_eq!(ui.calls(), ["scroll", "list", "save:0"], "{confirmed:?}");
            assert_eq!(
                report.errors[0]
                    .contains("OK was pressed but the sheet could not be confirmed gone"),
                confirmed == Some(false),
                "{:?}",
                report.errors
            );
            let reloaded = FileRing::load(state_dir.path());
            let entry = &reloaded.pending_for("방")[0];
            assert_eq!(entry.awaiting.as_deref(), Some(AWAITING_CONFIRMATION));
            assert_eq!(entry.dialog, warning_reply(None).dialog);
        }
    }

    /// A `press-save` refused for its window (not exactly one standard
    /// room window) pressed nothing and is final for the room: the pass
    /// stops, the file counts failed, and the windows are kept.
    #[test]
    fn capture_room_stops_on_a_press_refused_for_its_window() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let mut ui = FakeUi::new(downloads.path(), rows);
        ui.press_error = Some(format!(
            "{DRIVER_NAME} press-save: [REFUSED] 2 windows have the room's title ('방')"
        ));
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(ui.calls(), ["scroll", "list", "save:0"]);
        assert_eq!(
            (report.failed, report.pending, report.dialog_refusals),
            (1, 0, 0)
        );
        assert!(report.keep_windows);
        assert!(ring.pending_for("방").is_empty());
    }

    /// A scroll or press refused because a dialog is open (elsewhere:
    /// the room awaits nothing) ends the pass with no further input and no
    /// failure; it is counted, and the room's windows close as usual.
    #[test]
    fn capture_room_stops_without_a_failure_when_a_dialog_is_already_open() {
        for refused in ["scroll", "save"] {
            let downloads = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let state_dir = TempDir::new().unwrap();
            let rows = vec![
                row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
                row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
            ];
            let mut ui = FakeUi::new(downloads.path(), rows);
            ui.scroll_error = (refused == "scroll").then(|| dialog_refusal("scroll-bottom", "방"));
            ui.press_error = (refused == "save").then(|| dialog_refusal("press-save", "방"));
            let mut ring = FileRing::load(state_dir.path());

            let report = capture_room(
                &ui,
                &mut ring,
                &files_config(downloads.path()),
                "방",
                "bang",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );

            assert!(!report.keep_windows, "{refused}");
            assert_eq!(report.dialog_refusals, 1, "{refused}");
            assert_eq!(report.scroll_failed, refused == "scroll", "{refused}");
            assert_eq!(
                (
                    report.captured,
                    report.failed,
                    report.pending,
                    report.awaiting
                ),
                (0, 0, 0, 0),
                "{refused}"
            );
            let expected: &[&str] = if refused == "scroll" {
                &["scroll"]
            } else {
                &["scroll", "list", "save:0"]
            };
            assert_eq!(ui.calls(), expected, "{refused}");
            assert!(
                report.errors[0].contains("[REFUSED] a dialog is open on the room's window"),
                "{:?}",
                report.errors
            );
            assert!(ring.pending_for("방").is_empty());
        }
    }

    /// A `press-save` cut off by its timeout may have pressed: it is
    /// parked like a press (never failed), and the pass ends with the
    /// windows kept, so a slow driver never leads to a second Save.
    #[test]
    fn capture_room_parks_a_press_cut_off_by_its_timeout() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let mut ui = FakeUi::new(downloads.path(), rows);
        ui.press_error = Some(format!(
            "{DRIVER_NAME} press-save: {DRIVER_TIMEOUT} no reply within 20s"
        ));
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.failed, report.pending, report.awaiting), (0, 1, 0));
        assert!(report.keep_windows);
        assert_eq!(ui.calls(), ["scroll", "list", "save:0"]);
        assert!(
            report.errors[0].contains("parked as pending in case it went through"),
            "{:?}",
            report.errors
        );
        let reloaded = FileRing::load(state_dir.path());
        assert_eq!(reloaded.pending_for("방").len(), 1);
        assert_eq!(reloaded.pending_for("방")[0].name, "a.pdf");
        assert_eq!(
            reloaded.pending_for("방")[0].awaiting.as_deref(),
            Some(AWAITING_PRESS_UNKNOWN)
        );
        assert!(reloaded.receipts.is_empty());
        assert!(reloaded.claimed_paths.is_empty() && reloaded.claimed_files.is_empty());
        assert!(
            reloaded.has_awaiting(),
            "next-room guard must keep stray windows"
        );
        assert_eq!(
            reloaded.awaiting_confirmation()[0].awaiting,
            AWAITING_PRESS_UNKNOWN
        );
        let mut reloaded = reloaded;
        for _ in 0..2 {
            let next = capture_room(
                &ui,
                &mut reloaded,
                &files_config(downloads.path()),
                "방",
                "bang",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert!(next.keep_windows);
            assert_eq!(ui.calls(), ["scroll", "list", "save:0"]);
        }
        let future = today() + jiff::Span::new().days(4);
        let reconciled = reconcile_pending(&mut reloaded, downloads.path(), sync.path(), future);
        assert_eq!(
            (
                reconciled.expired,
                reconciled.declined,
                reconciled.still_pending
            ),
            (0, 0, 1)
        );
        assert!(reloaded.has_awaiting());
        fs::write(downloads.path().join("a.pdf"), vec![b'x'; 1024]).unwrap();
        let landed = reconcile_pending(&mut reloaded, downloads.path(), sync.path(), future);
        assert_eq!(landed.promoted, 1);
        assert!(!reloaded.has_awaiting());
        assert_eq!(manifest_lines(sync.path()).len(), 1);
        let again = reconcile_pending(&mut reloaded, downloads.path(), sync.path(), future);
        assert_eq!(again.promoted, 0);
    }

    /// A window or sheet after a press that is not a dialog is only
    /// recorded: a log line with its snapshot, no awaiting mark, and the pass
    /// goes on.
    #[test]
    fn capture_room_records_an_observed_window_and_goes_on() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let mut ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "a.pdf", 1024)
            .with_save(1, "b.pdf", 1024);
        ui.replies.insert(
            0,
            PressReply {
                observed: Some(SaveDialog {
                    owner: "window".to_string(),
                    role: "AXWindow".to_string(),
                    subrole: Some("AXDialog".to_string()),
                    ..SaveDialog::default()
                }),
                snapshot: Some("/state/snapshots/dialog-2.json".to_string()),
                ..PressReply::default()
            },
        );
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.awaiting), (2, 0), "{report:?}");
        assert!(!report.keep_windows);
        assert_eq!(ui.calls(), ["scroll", "list", "save:0", "save:1"]);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains(
                "Save for \"a.pdf\" in 방: a window that is not a dialog showed (role \
                 AXWindow, subrole AXDialog, titled false, buttons: ); recorded only \
                 (snapshot /state/snapshots/dialog-2.json)"
            ),
            "{:?}",
            report.errors
        );
        assert!(ring.awaiting_confirmation().is_empty());
    }

    /// An awaiting entry that ages out moves into the ring with its log
    /// line: the next pass does not press its row again, while the room's
    /// other file is pressed.
    #[test]
    fn an_aged_out_awaiting_entry_is_not_offered_again() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let key = file_key("방", Some("박다온"), None, "a.pdf", "1.0KB");
        let long_ago = state::fmt_time(&(state::now_local() - jiff::Span::new().days(4)));
        ring.add_pending(
            "방",
            PendingFile {
                awaiting: Some(AWAITING_CONFIRMATION.to_string()),
                dialog: Some(test_dialog()),
                ..pending_entry(&key, "a.pdf", 1024, &long_ago)
            },
        );

        let reconciled = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (reconciled.expired, reconciled.declined),
            (0, 1),
            "{:?}",
            reconciled.errors
        );
        assert_eq!(
            reconciled.errors,
            [
                "\"a.pdf\" in 방: confirmation declined or unanswered; not offered again; save it \
              manually; automatic attribution is no longer available"
            ]
        );
        assert!(ring.pending_for("방").is_empty());
        assert!(ring.contains("방", &key));

        let rows = vec![
            row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"]),
            row(1, true, &["박다온", "b.pdf", "Size: 1.0KB"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows).with_save(1, "b.pdf", 1024);
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!(ui.calls(), ["scroll", "list", "save:1"]);
        assert_eq!((report.captured, report.skipped), (1, 1));
    }

    /// Any `scroll-bottom` refusal ends the pass with no further driver
    /// call and keeps the room's windows open (no close by title); a scroll
    /// that merely failed still lists the loaded rows once.
    #[test]
    fn capture_room_ends_the_pass_on_a_scroll_refusal_but_not_on_a_scroll_failure() {
        let cases = [
            (
                "agent-kakao-driver scroll-bottom: [REFUSED] 2 windows have the room's title ('방')",
                &["scroll"][..],
            ),
            (
                "agent-kakao-driver scroll-bottom: the transcript has no vertical scroll bar",
                &["scroll", "list", "save:0"][..],
            ),
        ];
        for (error, expected) in cases {
            let downloads = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let state_dir = TempDir::new().unwrap();
            let rows = vec![row(0, true, &["박다온", "a.pdf", "Size: 1.0KB"])];
            let mut ui = FakeUi::new(downloads.path(), rows).with_save(0, "a.pdf", 1024);
            ui.scroll_error = Some(error.to_string());
            let mut ring = FileRing::load(state_dir.path());

            let report = capture_room(
                &ui,
                &mut ring,
                &files_config(downloads.path()),
                "방",
                "bang",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );

            assert_eq!(ui.calls(), expected, "{error}");
            assert!(report.scroll_failed, "{error}");
            assert_eq!(report.keep_windows, error.contains("[REFUSED]"), "{error}");
            assert_eq!(report.failed, 0, "{error}");
            assert!(report.errors[0].contains(error), "{:?}", report.errors);
        }
    }

    #[test]
    fn capture_room_adopts_a_file_already_in_the_download_dir() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // Saved by hand, or landed after a previous cycle gave up waiting.
        fs::write(downloads.path().join("보고서.hwp"), vec![b'x'; 1024]).unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let ui = FakeUi::new(downloads.path(), rows);
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed, report.pending), (1, 0, 0));
        assert!(
            !ui.calls().iter().any(|call| call.starts_with("save:")),
            "{:?}",
            ui.calls()
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("adopted") && note.contains("already in")),
            "{:?}",
            report.notes
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let lines = manifest_lines(sync.path());
        assert!(
            lines.iter().any(|line| line.contains("\"adopted\":true")),
            "an adopted entry is marked in the manifest"
        );
        assert_eq!(lines.len(), 1);
        let entry: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(
            entry["saved_path"],
            downloads.path().join("보고서.hwp").display().to_string()
        );
        assert!(ring.contains(
            "방",
            &file_key("방", Some("박다온"), None, "보고서.hwp", "1.0KB")
        ));
        // Adoption records the path as claimed, so a later attachment
        // sharing this name cannot adopt the same file again.
        assert!(ring.path_claimed(&downloads.path().join("보고서.hwp")));
    }

    // Same name and size, but only the suffixed download is recent.
    fn late_pair(dir: &Path) -> (PathBuf, PathBuf) {
        let exact = dir.join("garden.pdf");
        let suffix = dir.join("garden (1).pdf");
        fs::write(&exact, [0; 1024]).unwrap();
        fs::File::open(&exact)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(5 * 24 * 60 * 60))
            .unwrap();
        fs::write(&suffix, [1; 1024]).unwrap();
        (exact, suffix)
    }

    #[test]
    fn adoption_finds_a_recent_suffix_without_pressing_save() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let (exact, suffix) = late_pair(downloads.path());
        let ui = FakeUi::new(
            downloads.path(),
            vec![row(0, true, &["garden.pdf", "Size: 1.0KB"])],
        )
        .with_save(0, "garden (2).pdf", 1024);
        let mut ring = FileRing::default();
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "Orchard",
            "orchard",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(ui.calls(), ["scroll", "list"]);
        assert_eq!(report.captured, 1);
        let lines = manifest_values(sync.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["adopted"], true);
        assert_eq!(lines[0]["saved_path"], suffix.display().to_string());
        assert!(!ring.path_claimed(&exact));
        assert!(adopt_existing_file(
            downloads.path(),
            "garden.pdf",
            Some(1024),
            &ring.claimed_paths_seed(),
            &ring,
            None
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn an_eligible_exact_name_still_beats_a_newer_suffix() {
        let downloads = TempDir::new().unwrap();
        let (exact, _) = late_pair(downloads.path());
        fs::File::open(&exact)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        assert_eq!(
            adopt_existing_file(
                downloads.path(),
                "garden.pdf",
                Some(1024),
                &HashSet::new(),
                &FileRing::default(),
                None
            )
            .unwrap(),
            Some(exact)
        );
    }

    #[test]
    fn capture_room_does_not_adopt_a_stale_file_and_presses_save_instead() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // A same-named file from long ago: an unrelated leftover, not
        // today's attachment. KakaoTalk writes the `(1)` duplicate form when
        // Save is pressed and a file of that name already exists.
        let stale = downloads.path().join("보고서.hwp");
        fs::write(&stale, vec![b'x'; 1024]).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
        fs::File::open(&stale).unwrap().set_modified(old).unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서 (1).hwp", 1024);
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed, report.pending), (1, 0, 0));
        assert!(
            ui.calls().iter().any(|call| call == "save:0"),
            "{:?}",
            ui.calls()
        );
        assert!(
            !report.notes.iter().any(|note| note.contains("adopted")),
            "{:?}",
            report.notes
        );
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("보고서 (1).hwp"), "{lines:?}");
    }

    #[test]
    fn capture_room_does_not_adopt_a_path_already_claimed() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // Fresh, right size — would otherwise be adopted — but already
        // attributed to an earlier attachment.
        let existing = downloads.path().join("보고서.hwp");
        fs::write(&existing, vec![b'x'; 1024]).unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
        )];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서 (1).hwp", 1024);
        let mut ring = FileRing::load(state_dir.path());
        ring.claim_path(&existing);

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed, report.pending), (1, 0, 0));
        assert!(
            ui.calls().iter().any(|call| call == "save:0"),
            "{:?}",
            ui.calls()
        );
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("보고서 (1).hwp"), "{lines:?}");
    }

    #[test]
    fn capture_room_never_adopts_when_the_row_has_no_parsed_size() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        // Fresh, name-matching, but the row never carried a "Size:" text —
        // matching by name alone is too weak to trust.
        fs::write(downloads.path().join("보고서.hwp"), vec![b'x'; 999]).unwrap();
        let rows = vec![row(
            0,
            true,
            &["박다온", "보고서.hwp", "Expiry : ~6/3/2027"],
        )];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서 (1).hwp", 500);
        let mut ring = FileRing::load(state_dir.path());

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed, report.pending), (0, 0, 0));
        assert_eq!(ui.calls(), ["scroll", "list"]);
        assert!(report.errors.iter().any(|e| e.contains("file size")));
        assert!(ring.claimed_paths.is_empty() && ring.receipts.is_empty());
        assert!(manifest_lines(sync.path()).is_empty());
    }

    #[test]
    fn reconcile_pending_promotes_a_shared_download_once_across_rooms() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let now = now_local_string();
        // Two rooms, each pending the same name and size — the classic
        // "sent to two group chats" case. Only one physical file exists.
        ring.add_pending("방1", pending_entry("k1", "보고서.hwp", 1024, &now));
        ring.add_pending("방2", pending_entry("k2", "보고서.hwp", 1024, &now));
        fs::write(downloads.path().join("보고서.hwp"), vec![b'x'; 1024]).unwrap();

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.still_pending),
            (1, 1),
            "{:?}",
            report.errors
        );
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 1, "{lines:?}");
        // Exactly one of the two rooms was promoted; the other is still
        // waiting for its own file to land.
        let room1_done = ring.pending_for("방1").is_empty();
        let room2_done = ring.pending_for("방2").is_empty();
        assert_ne!(room1_done, room2_done, "one room should still be pending");
        assert!(room1_done, "equal presses are ordered by key");
    }

    #[test]
    fn pending_downloads_choose_closest_size_in_every_room_and_file_order() {
        for reverse_rooms in [false, true] {
            for reverse_copies in [false, true] {
                let downloads = TempDir::new().unwrap();
                let sync = TempDir::new().unwrap();
                let mut ring = FileRing::default();
                let now = now_local_string();
                let mut requests = [("First", 1000), ("Second", 1040)];
                if reverse_rooms {
                    requests.reverse();
                }
                for (room, size) in requests {
                    let mut pending = pending_entry(room, "same.pdf", size, &now);
                    pending.message_id = Some(format!("message-{room}"));
                    pending.sender = Some(format!("sender-{room}"));
                    pending.slug = room.to_lowercase();
                    ring.add_pending(room, pending);
                }
                let mut paths = [
                    downloads.path().join("same.pdf"),
                    downloads.path().join("same (1).pdf"),
                ];
                if reverse_copies {
                    paths.reverse();
                }
                fs::write(&paths[0], [0; 1001]).unwrap();
                fs::write(&paths[1], [0; 1039]).unwrap();
                let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());
                assert_eq!(report.promoted, 2, "{:?}", report.errors);
                let lines = manifest_values(sync.path());
                for ((line, room), path) in lines.iter().zip(["First", "Second"]).zip(paths) {
                    assert_eq!(line["chat"], room);
                    assert_eq!(line["message_id"], format!("message-{room}"));
                    assert_eq!(line["sender"], format!("sender-{room}"));
                    assert_eq!(line["saved_path"], path.display().to_string());
                }
            }
        }
    }

    #[test]
    fn one_room_breaks_equal_size_ties_by_press_time_then_key() {
        let mut ring = FileRing::default();
        let now = state::now_local();
        let latest = state::fmt_time(&now);
        let first = state::fmt_time(&(now - jiff::Span::new().seconds(1)));
        ring.add_pending("Room", pending_entry("a", "same.pdf", 1000, &latest));
        ring.add_pending("Room", pending_entry("c", "same.pdf", 1000, &first));
        ring.add_pending("Room", pending_entry("b", "same.pdf", 1000, &first));
        assert_eq!(
            pending_owner(&ring, None, "same.pdf", 1000, SystemTime::now()),
            Some(("Room", "b"))
        );
    }

    #[test]
    fn a_file_claim_survives_a_changed_device_number() {
        let state = TempDir::new().unwrap();
        let path = state.path().join("orchard.pdf");
        fs::write(&path, b"fixture").unwrap();
        let mut ring = FileRing::load(state.path());
        ring.claim_path(&path);
        // Simulate the previous mount without changing the actual filesystem.
        let mut previous = rustix::fs::lstat(&path).unwrap();
        previous.st_dev = previous.st_dev.wrapping_add(1);
        ring.claimed_files
            .insert(path.display().to_string(), identity_from_stat(&previous));
        ring.persist().unwrap();

        let loaded = FileRing::load(state.path());
        assert!(loaded.path_claimed(&path));
        assert!(loaded.claimed_paths_seed().contains(&path));
        fs::write(&path, b"larger replacement").unwrap();
        assert!(!loaded.path_claimed(&path));
    }

    #[test]
    fn moving_a_claimed_file_allows_a_late_replacement_but_never_an_unchanged_file() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let path = downloads.path().join("same.pdf");
        let now = now_local_string();
        let mut ring = FileRing::load(state.path());
        ring.add_pending("Room", pending_entry("first", "same.pdf", 1024, &now));
        fs::write(&path, [0; 1024]).unwrap();
        let run =
            |ring: &mut FileRing| reconcile_pending(ring, downloads.path(), sync.path(), today());
        assert_eq!(run(&mut ring).promoted, 1);
        ring.add_pending("Room", pending_entry("next", "same.pdf", 1024, &now));
        ring.persist().unwrap();
        let mut ring = FileRing::load(state.path());
        assert_eq!(run(&mut ring).still_pending, 1);
        fs::rename(&path, downloads.path().join("moved.pdf")).unwrap();
        fs::write(&path, [1; 1024]).unwrap();
        assert!(!ring.path_claimed(&path));
        let mut ring = FileRing::load(state.path());
        assert_eq!(run(&mut ring).promoted, 1);
        assert!(ring.path_claimed(&path));
        assert_eq!(manifest_lines(sync.path()).len(), 2);
    }

    #[test]
    fn path_only_claims_keep_existing_files_and_upgrade_to_file_identity() {
        let state = TempDir::new().unwrap();
        let path = state.path().join("old.pdf");
        fs::write(&path, "fixture").unwrap();
        let old = serde_json::json!({"rings": {}, "claimed_paths": [path]});
        fs::write(state.path().join("files.json"), old.to_string()).unwrap();
        let ring = FileRing::load(state.path());
        assert!(ring.path_claimed(&path));
        ring.persist().unwrap();
        fs::write(&path, "changed content").unwrap();
        assert!(!FileRing::load(state.path()).path_claimed(&path));
    }

    #[test]
    fn a_legacy_manifest_path_does_not_exclude_a_newer_occupant() {
        let dir = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let name = "sample.pdf";
        let old = state::fmt_time(&(state::now_local() - jiff::Span::new().hours(1)));
        let line = serde_json::json!({
            "schema": MANIFEST_SCHEMA, "chat": "Room", "room_slug": "room",
            "name": name, "size_label": "1KB", "saved_path": dir.path().join(name),
            "captured_at": old,
        });
        append_manifest(sync.path(), &serde_json::from_value(line).unwrap()).unwrap();
        let mut ring = FileRing::default();
        ring.add_pending(
            "Room",
            pending_entry("new", name, 1024, &now_local_string()),
        );
        fs::write(dir.path().join(name), [0; 1024]).unwrap();
        let report = reconcile_pending(&mut ring, dir.path(), sync.path(), today());
        assert_eq!(report.promoted, 1, "{:?}", report.errors);
        assert_eq!(manifest_lines(sync.path()).len(), 2);
    }

    fn older_replacement(path: &Path) {
        fs::rename(path, path.with_extension("moved")).unwrap();
        fs::write(path, [1; 1024]).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }

    #[test]
    fn adoption_records_a_replacement_with_an_older_mtime() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let path = downloads.path().join("garden.pdf");
        fs::write(&path, [0; 1024]).unwrap();
        let adopt = |sender: &str| {
            let ui = FakeUi::new(
                downloads.path(),
                vec![row(0, true, &[sender, "garden.pdf", "Size: 1KB"])],
            );
            let report = capture_room(
                &ui,
                &mut FileRing::load(state.path()),
                &files_config(downloads.path()),
                "Garden",
                "garden",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            assert!(!ui.calls().iter().any(|call| call.starts_with("save:")));
            assert_eq!(report.captured, 1, "{:?}", report.errors);
        };
        adopt("Brook");
        older_replacement(&path);
        adopt("Reed");
        let lines = manifest_values(sync.path());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["sender"], "Reed");
        assert_eq!(lines[1]["adopted"], true);
    }

    #[test]
    fn reconcile_records_an_older_replacement_once_even_after_losing_the_ring_update() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let path = downloads.path().join("garden.pdf");
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().minutes(2)));
        let run =
            |ring: &mut FileRing| reconcile_pending(ring, downloads.path(), sync.path(), today());
        fs::write(&path, [0; 1024]).unwrap();
        let mut ring = FileRing::load(state.path());
        ring.add_pending(
            "Garden",
            pending_entry("first", "garden.pdf", 1024, &pressed),
        );
        assert_eq!(run(&mut ring).promoted, 1);
        ring.add_pending(
            "Garden",
            pending_entry("next", "garden.pdf", 1024, &pressed),
        );
        ring.persist().unwrap();
        let snapshot = state.path().join("files.json");
        let before = fs::read(&snapshot).unwrap();
        older_replacement(&path);
        let report = run(&mut FileRing::load(state.path()));
        assert_eq!(report.promoted, 1, "{:?}", report.errors);
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 2);
        let receipts = state.path().join(RECEIPTS);
        assert!(!sync.path().join(RECEIPTS).exists());
        assert!(!fs::read_to_string(&receipts)
            .unwrap()
            .contains("garden.pdf"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(receipts.metadata().unwrap().permissions().mode() & 0o077, 0);

        // The append survived but the ring still claims the first occupant.
        fs::write(&snapshot, &before).unwrap();
        let mut restarted = FileRing::load(state.path());
        let retry = run(&mut restarted);
        assert_eq!((retry.promoted, retry.still_pending), (0, 0));
        assert!(retry.errors.is_empty(), "{:?}", retry.errors);
        assert!(restarted.pending_for("Garden").is_empty());
        assert!(restarted.path_claimed(&path));
        assert_eq!(manifest_lines(sync.path()), lines);

        // With both the new claim and its receipt gone, the first claim
        // alone cannot prove which file the second line recorded.
        fs::write(&snapshot, before).unwrap();
        fs::remove_file(receipts).unwrap();
        let uncertain = run(&mut FileRing::load(state.path()));
        assert_eq!((uncertain.promoted, uncertain.still_pending), (0, 1));
        assert!(!uncertain.errors.is_empty());
        assert_eq!(manifest_lines(sync.path()), lines);
    }

    #[test]
    fn receipt_retirement_requires_a_missing_settled_claim_and_no_open_request() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().minutes(2)));
        let names = ["gone.pdf", "here.pdf", "pending.pdf", "retry.pdf"];
        for name in names {
            fs::write(downloads.path().join(name), [0; 1024]).unwrap();
            ring.add_pending("Garden", pending_entry(name, name, 1024, &pressed));
        }
        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());
        assert_eq!(report.promoted, 4, "{:?}", report.errors);

        // A pending press or a replacement whose append outlived the ring
        // update must still be identifiable if the download returns.
        let saved = |name: &str| downloads.path().join(name).display().to_string();
        ring.add_pending(
            "Garden",
            pending_entry("pending.pdf", "pending.pdf", 1024, &pressed),
        );
        ring.claimed_files
            .insert(saved("retry.pdf"), "previous".into());
        ring.persist().unwrap();
        for name in ["gone.pdf", "pending.pdf", "retry.pdf"] {
            fs::remove_file(saved(name)).unwrap();
        }
        let journal = state.path().join("photo-pending.json");
        fs::write(&journal, "unreadable journal").unwrap();
        assert_eq!(FileRing::load(state.path()).receipts.len(), 4);
        fs::remove_file(journal).unwrap();

        let restarted = FileRing::load(state.path());
        assert_eq!(restarted.receipts.len(), 3);
        let disk = load_receipts(state.path()).unwrap();
        assert_eq!(disk.len(), 3);
        for name in names {
            assert_eq!(
                disk.contains_key(&receipt_hash(&saved(name))),
                name != "gone.pdf"
            );
        }
        assert_eq!(manifest_lines(sync.path()).len(), 4);
    }

    #[test]
    fn a_failed_receipt_write_leaves_no_line_and_retries_without_a_press() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().minutes(2)));
        ring.add_pending(
            "Garden",
            pending_entry("next", "garden.pdf", 1024, &pressed),
        );
        ring.persist().unwrap();
        let saved = downloads.path().join("garden.pdf");
        fs::write(&saved, [0; 1024]).unwrap();
        let run =
            |ring: &mut FileRing| reconcile_pending(ring, downloads.path(), sync.path(), today());
        let receipts = state.path().join(RECEIPTS);
        fs::create_dir(&receipts).unwrap();
        let blocked = run(&mut ring);
        assert_eq!((blocked.promoted, blocked.still_pending), (0, 1));
        assert!(blocked.errors.iter().any(|err| err.contains(RECEIPTS)));
        assert!(manifest_lines(sync.path()).is_empty());
        assert!(!ring.path_claimed(&saved));
        assert!(FileRing::load(state.path()).read_error.is_some());

        fs::remove_dir(&receipts).unwrap();
        assert_eq!(run(&mut FileRing::load(state.path())).promoted, 1);
        assert_eq!(manifest_lines(sync.path()).len(), 1);
        fs::write(&receipts, "{").unwrap();
        assert!(FileRing::load(state.path()).read_error.is_some());
        assert_eq!(fs::read(&receipts).unwrap(), b"{");
    }

    #[test]
    fn ambiguous_manifest_match_keeps_the_request_open() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let path = downloads.path().join("garden.pdf");
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().minutes(2)));
        fs::write(&path, [0; 1024]).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let mut ring = FileRing::load(state.path());
        let line = serde_json::json!({
            "schema": MANIFEST_SCHEMA, "chat": "Garden", "room_slug": "bang",
            "name": "garden.pdf", "size_label": "1KB", "saved_path": path,
            "captured_at": capture_time(&ring),
        });
        append_manifest(sync.path(), &serde_json::from_value(line).unwrap()).unwrap();
        ring.add_pending(
            "Garden",
            pending_entry("unknown", "garden.pdf", 1024, &pressed),
        );
        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());
        assert_eq!((report.promoted, report.still_pending), (0, 1));
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("cannot distinguish")));
        assert_eq!(ring.pending_for("Garden").len(), 1);
        assert!(!ring.path_claimed(&path));
        assert_eq!(manifest_lines(sync.path()).len(), 1);
    }

    #[test]
    fn lost_ring_update_does_not_repeat_a_flat_manifest_line() {
        let downloads = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let mut ring = FileRing::load(state.path());
        ring.add_pending(
            "Room",
            pending_entry("key", "late.pdf", 1024, &now_local_string()),
        );
        ring.persist().unwrap();
        let snapshot = state.path().join("files.json");
        let before = fs::read(&snapshot).unwrap();
        fs::write(downloads.path().join("late.pdf"), [0; 1024]).unwrap();
        let run =
            |ring: &mut FileRing| reconcile_pending(ring, downloads.path(), sync.path(), today());
        assert_eq!(run(&mut ring).promoted, 1);
        fs::write(snapshot, before).unwrap();
        let mut restarted = FileRing::load(state.path());
        assert_eq!(run(&mut restarted).promoted, 0);
        assert!(restarted.pending_for("Room").is_empty());
        assert_eq!(manifest_lines(sync.path()).len(), 1);
    }

    #[test]
    fn renamed_pending_promotes_once_and_retains_stable_and_legacy_keys() {
        let downloads = TempDir::new().unwrap();
        let bus = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let dir = state.path();
        let mut ring = FileRing::load(dir);
        let mut p = pending_entry("", "synthetic.bin", 1024, &now_local_string());
        p.sender = None;
        p.key = file_key("A", None, p.time_raw.as_deref(), &p.name, &p.size_label);
        let stable = stable_key("A", &p.name, &p.size_label, p.expiry.as_ref().unwrap());
        ring.add_pending("A", p.clone());
        ring.save(dir).unwrap();
        fs::write(
            dir.join("files.json"),
            renamed_files(dir, "A", "B").unwrap(),
        )
        .unwrap();
        let mut ring = FileRing::load(dir);
        assert_eq!(ring.pending_for("B").len(), 1);
        fs::write(downloads.path().join(&p.name), vec![0; 1024]).unwrap();
        assert_eq!(
            reconcile_pending(&mut ring, downloads.path(), bus.path(), today()).promoted,
            1
        );
        let mut ring = FileRing::load(dir);
        assert!(ring.contains("B", &p.key) && ring.contains("B", &stable));
        assert_eq!(ring.origin("B"), "A");
        assert_eq!(
            reconcile_pending(&mut ring, downloads.path(), bus.path(), today()).promoted,
            0
        );
    }

    #[test]
    fn reconcile_pending_persists_each_promotion_before_returning() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let now = now_local_string();
        ring.add_pending("방", pending_entry("k1", "보고서.hwp", 1024, &now));
        fs::write(downloads.path().join("보고서.hwp"), vec![b'x'; 1024]).unwrap();

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());
        assert_eq!(report.promoted, 1, "{:?}", report.errors);

        // No explicit save: a relay killed right after the promotion must
        // find the key captured, not pending, or it appends the manifest
        // line a second time.
        let reloaded = FileRing::load(state_dir.path());
        assert!(reloaded.pending_for("방").is_empty());
        assert!(reloaded.contains("방", "k1"));
    }

    #[test]
    fn reconcile_pending_promotes_a_landed_file_in_either_name_form() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let now = now_local_string();
        ring.add_pending("방", pending_entry("k1", "보고서.hwp", 1024, &now));
        ring.add_pending("방", pending_entry("k2", "계획서.pdf", 2048, &now));
        // One under its own name, one under KakaoTalk's duplicate form.
        fs::write(downloads.path().join("보고서.hwp"), vec![b'x'; 1024]).unwrap();
        fs::write(downloads.path().join("계획서 (1).pdf"), vec![b'x'; 2048]).unwrap();

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (2, 0, 0),
            "{:?}",
            report.errors
        );
        let lines = manifest_lines(sync.path());
        assert_eq!(lines.len(), 2);
        assert!(
            lines.iter().any(|line| line.contains("계획서 (1).pdf")),
            "{lines:?}"
        );
        let promoted: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(promoted["chat"], "방");
        assert_eq!(promoted["room_slug"], "bang");
        assert_eq!(promoted["sender"], "박다온");
        assert_eq!(promoted["time_raw"], "3:13 PM");
        assert!(ring.pending_for("방").is_empty());
        assert!(ring.contains("방", "k1"));
        assert!(ring.contains("방", "k2"));
        assert_eq!(ring.ring_len("방"), 2);
    }

    #[test]
    fn reconcile_pending_promotes_an_nfc_pending_name_against_an_nfd_disk_file() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        // Keep the press clear of the filesystem's mtime rounding boundary.
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().seconds(2)));
        // The pending entry's name is NFC, as read from the accessibility
        // tree; the file KakaoTalk actually wrote to disk is NFD, as macOS
        // stores Korean filenames.
        ring.add_pending("방", pending_entry("k1", "보고서.hwp", 1024, &pressed));
        let nfd_name: String = "보고서.hwp".nfd().collect();
        fs::write(downloads.path().join(&nfd_name), vec![b'x'; 1024]).unwrap();

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (1, 0, 0),
            "{:?}",
            report.errors
        );
        assert!(ring.pending_for("방").is_empty());
        assert!(ring.contains("방", "k1"));
    }

    #[test]
    fn reconcile_pending_leaves_a_missing_file_pending() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        ring.add_pending(
            "방",
            pending_entry("k1", "아직.pdf", 1024, &now_local_string()),
        );

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (0, 0, 1)
        );
        assert!(manifest_lines(sync.path()).is_empty());
        assert_eq!(ring.pending_for("방").len(), 1);
    }

    #[test]
    fn reconcile_pending_drops_entries_after_three_days_or_past_expiry() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let long_ago = state::fmt_time(&(state::now_local() - jiff::Span::new().days(4)));
        ring.add_pending("방", pending_entry("k1", "오래된.pdf", 1024, &long_ago));
        let mut expired = pending_entry("k2", "만료.pdf", 1024, &now_local_string());
        expired.expiry = Some("2026-08-01".to_string());
        ring.add_pending("방", expired);

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (0, 2, 0)
        );
        assert!(ring.pending_for("방").is_empty());
        assert!(!ring.contains("방", "k1"));
        assert!(
            report.errors.iter().any(|err| err.contains("3 days")),
            "{:?}",
            report.errors
        );
        assert!(
            report.errors.iter().any(|err| err.contains("expiry")),
            "{:?}",
            report.errors
        );
        assert!(manifest_lines(sync.path()).is_empty());
    }

    fn check_late_suffix(awaiting: bool) {
        let root = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        // An unrecognised arrival here would be dropped or declared declined.
        let pressed = state::fmt_time(&(state::now_local() - jiff::Span::new().days(4)));
        let mut entry = pending_entry("late", "garden.pdf", 1024, &pressed);
        if awaiting {
            entry.awaiting = Some(AWAITING_CONFIRMATION.into());
            entry.dialog = Some(test_dialog());
        }
        ring.add_pending("Orchard", entry);
        let (exact, suffix) = late_pair(root.path());
        let run = |ring: &mut FileRing| reconcile_pending(ring, root.path(), sync.path(), today());
        let result = run(&mut ring);
        assert_eq!(
            (result.promoted, result.expired, result.declined),
            (1, 0, 0)
        );
        assert!(ring.pending_for("Orchard").is_empty());
        let mut restarted = FileRing::load(state_dir.path());
        assert!(restarted.path_claimed(&suffix) && !restarted.path_claimed(&exact));
        restarted.add_pending(
            "Grove",
            pending_entry("other", "garden.pdf", 1024, &pressed),
        );
        assert_eq!(run(&mut restarted).promoted, 0);
        let lines = manifest_values(sync.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["saved_path"], suffix.display().to_string());
        assert!(lines[0].get("adopted").is_none());
    }

    #[test]
    fn an_ordinary_pending_press_finds_a_late_suffix() {
        check_late_suffix(false);
    }

    #[test]
    fn a_confirmed_download_finds_a_late_suffix() {
        check_late_suffix(true);
    }

    fn legacy_pending_ring(state_dir: &Path, awaiting: Option<&str>) -> (FileRing, SystemTime) {
        // The old writer stamped the entry after Save returned, even on timeout.
        let recorded = state::fmt_time(&(state::now_local() - jiff::Span::new().days(4)));
        let file = serde_json::json!({
            "rings": {}, "seeded": true,
            "pending": {"Orchard": [{
                "key": "old", "slug": "orchard", "name": "garden.pdf",
                "size_bytes": 1024, "size_label": "1.0KB",
                "pressed_at": recorded, "awaiting": awaiting
            }]}
        });
        fs::write(state_dir.join("files.json"), file.to_string()).unwrap();
        let time = state::parse_rfc3339(&recorded).unwrap();
        (FileRing::load(state_dir), time.try_into().unwrap())
    }

    #[test]
    fn legacy_pending_recovers_arrivals_during_save_after_an_upgrade() {
        for awaiting in [
            None,
            Some(AWAITING_CONFIRMATION),
            Some(AWAITING_PRESS_UNKNOWN),
        ] {
            let root = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let state_dir = TempDir::new().unwrap();
            let (mut ring, recorded) = legacy_pending_ring(state_dir.path(), awaiting);
            let (dir, seconds) = if awaiting == Some(AWAITING_PRESS_UNKNOWN) {
                (root.path().join("orchard"), 60)
            } else {
                (root.path().to_owned(), 10)
            };
            fs::create_dir_all(&dir).unwrap();
            let (exact, suffix) = late_pair(&dir);
            fs::File::open(&suffix)
                .unwrap()
                .set_modified(recorded - Duration::from_secs(seconds))
                .unwrap();

            // Adding a new press and restarting must preserve each entry's cutoff.
            let current = pending_entry("new", "seed.pdf", 1024, &now_local_string());
            let start =
                SystemTime::try_from(state::parse_rfc3339(&current.pressed_at).unwrap()).unwrap();
            let seed = root.path().join(&current.name);
            fs::write(&seed, [0; 1024]).unwrap();
            fs::File::open(&seed)
                .unwrap()
                .set_modified(start - Duration::from_secs(1))
                .unwrap();
            ring.add_pending("Orchard", current);
            ring.persist().unwrap();
            let mut ring = FileRing::load(state_dir.path());
            assert_eq!(ring.pending_for("Orchard").len(), 2);
            let result = reconcile_pending(&mut ring, root.path(), sync.path(), today());
            assert_eq!(
                (
                    result.promoted,
                    result.expired,
                    result.declined,
                    result.still_pending
                ),
                (1, 0, 0, 1),
                "{awaiting:?}"
            );
            let restarted = FileRing::load(state_dir.path());
            assert!(restarted.path_claimed(&suffix) && !restarted.path_claimed(&exact));
            assert_eq!(restarted.pending_for("Orchard")[0].key, "new");
            assert_eq!(manifest_lines(sync.path()).len(), 1);
        }
    }

    #[test]
    fn legacy_pending_limits_the_allowance_and_prefers_a_more_recent_suffix() {
        let root = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let (mut ring, recorded) =
            legacy_pending_ring(state_dir.path(), Some(AWAITING_PRESS_UNKNOWN));
        let run = |ring: &mut FileRing| reconcile_pending(ring, root.path(), sync.path(), today());
        let exact = root.path().join("garden.pdf");
        fs::write(&exact, [0; 1024]).unwrap();
        let file = fs::File::open(&exact).unwrap();
        file.set_modified(recorded - Duration::from_secs(61))
            .unwrap();
        assert_eq!(run(&mut ring).still_pending, 1);

        file.set_modified(recorded - Duration::from_secs(10))
            .unwrap();
        let folder = root.path().join("orchard");
        fs::create_dir(&folder).unwrap();
        let suffix = folder.join("garden (1).pdf");
        fs::write(&suffix, [1; 1024]).unwrap();
        assert_eq!(run(&mut ring).promoted, 1);
        assert!(ring.path_claimed(&suffix) && !ring.path_claimed(&exact));
    }

    #[test]
    fn a_replacement_at_a_claimed_path_must_reach_the_pending_press_time() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let path = downloads.path().join("garden.pdf");
        fs::write(&path, [0; 1024]).unwrap();
        let mut ring = FileRing::load(state_dir.path());
        ring.claim_path(&path);
        assert!(ring.path_claimed(&path));
        let pressed = now_local_string();
        let cutoff = SystemTime::try_from(state::parse_rfc3339(&pressed).unwrap()).unwrap();
        ring.add_pending(
            "Garden",
            pending_entry("next", "garden.pdf", 1024, &pressed),
        );
        ring.persist().unwrap();

        older_replacement(&path);
        let file = fs::File::open(&path).unwrap();
        file.set_modified(cutoff - Duration::from_secs(1)).unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let run =
            |ring: &mut FileRing| reconcile_pending(ring, downloads.path(), sync.path(), today());
        let before = run(&mut ring);
        assert_eq!((before.promoted, before.still_pending), (0, 1));
        assert_eq!(ring.pending_for("Garden")[0].key, "next");
        assert!(!ring.path_claimed(&path));
        assert!(manifest_lines(sync.path()).is_empty());

        file.set_modified(cutoff).unwrap();
        let at_press = run(&mut ring);
        assert_eq!((at_press.promoted, at_press.still_pending), (1, 0));
        assert!(ring.pending_for("Garden").is_empty());
        assert!(ring.path_claimed(&path));
        assert_eq!(run(&mut FileRing::load(state_dir.path())).promoted, 0);
        assert_eq!(manifest_lines(sync.path()).len(), 1);
    }

    #[test]
    fn a_file_one_second_before_the_press_stays_unclaimed_in_both_folders() {
        for in_room in [false, true] {
            let root = TempDir::new().unwrap();
            let sync = TempDir::new().unwrap();
            let mut ring = FileRing::default();
            let pressed = state::now_local() - jiff::Span::new().minutes(2);
            let entry = pending_entry("p", "garden.pdf", 1024, &state::fmt_time(&pressed));
            let dir = if in_room {
                root.path().join(&entry.slug)
            } else {
                root.path().to_owned()
            };
            fs::create_dir_all(&dir).unwrap();
            let exact = dir.join(&entry.name);
            fs::write(&exact, [0; 1024]).unwrap();
            let cutoff =
                SystemTime::try_from(state::parse_rfc3339(&entry.pressed_at).unwrap()).unwrap();
            let file = fs::File::open(&exact).unwrap();
            file.set_modified(cutoff - Duration::from_secs(1)).unwrap();
            ring.add_pending("Orchard", entry);
            let result = reconcile_pending(&mut ring, root.path(), sync.path(), today());
            assert_eq!((result.promoted, result.still_pending), (0, 1));
            assert!(manifest_lines(sync.path()).is_empty());

            file.set_modified(cutoff).unwrap();
            let at_press = reconcile_pending(&mut ring, root.path(), sync.path(), today());
            assert_eq!(at_press.promoted, 1);
        }
    }

    #[test]
    fn reconcile_pending_does_not_promote_a_stale_file_that_predates_the_press() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        // Pressed just now, but a same-name/size file already sat in the
        // download folder from 5 days ago — an unrelated leftover, not the
        // file this press is waiting for.
        let stale = downloads.path().join("오래된.pdf");
        fs::write(&stale, vec![b'x'; 1024]).unwrap();
        let old = SystemTime::now() - Duration::from_secs(5 * 24 * 60 * 60);
        fs::File::open(&stale).unwrap().set_modified(old).unwrap();
        ring.add_pending(
            "방",
            pending_entry("k1", "오래된.pdf", 1024, &now_local_string()),
        );

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (0, 0, 1),
            "{:?}",
            report.errors
        );
        assert!(manifest_lines(sync.path()).is_empty());
        assert_eq!(ring.pending_for("방").len(), 1);
    }

    #[test]
    fn reconcile_pending_promotes_a_file_that_lands_after_the_press() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        ring.add_pending(
            "방",
            pending_entry("k1", "방금.pdf", 1024, &now_local_string()),
        );
        // Landed just now, at (or after) the press: this is the download.
        fs::write(downloads.path().join("방금.pdf"), vec![b'x'; 1024]).unwrap();

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (1, 0, 0),
            "{:?}",
            report.errors
        );
        assert_eq!(manifest_lines(sync.path()).len(), 1);
        assert!(ring.pending_for("방").is_empty());
        assert!(ring.contains("방", "k1"));
    }

    #[test]
    fn reconcile_pending_never_promotes_an_unparseable_pressed_at() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        fs::write(downloads.path().join("깨짐.pdf"), vec![b'x'; 1024]).unwrap();
        ring.add_pending(
            "방",
            pending_entry("k1", "깨짐.pdf", 1024, "not-a-timestamp"),
        );

        let report = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (report.promoted, report.expired, report.still_pending),
            (0, 1, 0),
            "{:?}",
            report.errors
        );
        assert!(manifest_lines(sync.path()).is_empty());
        assert!(ring.pending_for("방").is_empty());
        assert!(!ring.contains("방", "k1"));
    }

    /// An entry awaiting a confirmation dialog is promoted, with its
    /// message link, only once its file lands.
    #[test]
    fn reconcile_pending_promotes_an_awaiting_entry_only_once_its_file_lands() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let awaiting = |key: &str, name: &str, pressed_at: &str| PendingFile {
            message_id: Some("sha256:dialog".to_string()),
            awaiting: Some(AWAITING_CONFIRMATION.to_string()),
            dialog: Some(test_dialog()),
            ..pending_entry(key, name, 1024, pressed_at)
        };
        ring.add_pending("방", awaiting("k1", "확인필요.pdf", &now_local_string()));

        // Not answered yet: nothing on disk.
        let first = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(
            (
                first.promoted,
                first.expired,
                first.declined,
                first.still_pending
            ),
            (0, 0, 0, 1),
            "{:?}",
            first.errors
        );
        assert!(manifest_lines(sync.path()).is_empty());
        assert_eq!(ring.awaiting_confirmation().len(), 1);

        // The operator answered; the file landed.
        fs::write(downloads.path().join("확인필요.pdf"), vec![b'x'; 1024]).unwrap();
        let second = reconcile_pending(&mut ring, downloads.path(), sync.path(), today());

        assert_eq!(second.promoted, 1, "{:?}", second.errors);
        assert_eq!(
            manifest_values(sync.path())[0]["message_id"],
            "sha256:dialog"
        );
        assert!(ring.contains("방", "k1"));
        assert!(ring.pending_for("방").is_empty());
        assert!(ring.awaiting_confirmation().is_empty());
    }

    #[test]
    fn file_ring_round_trips_pending_entries_and_counts_them_as_contained() {
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let entry = pending_entry("k1", "보고서.hwp", 1024, &now_local_string());
        ring.add_pending("방", entry.clone());
        // The same key twice is one entry: pressing Save twice is what makes
        // KakaoTalk write a duplicate.
        ring.add_pending("방", entry.clone());
        assert_eq!(ring.pending_for("방").len(), 1);
        assert!(ring.contains("방", "k1"));
        assert!(!ring.contains("다른방", "k1"));
        ring.save(state_dir.path()).unwrap();

        let mut reloaded = FileRing::load(state_dir.path());
        assert_eq!(reloaded.pending_for("방"), [entry].as_slice());
        assert!(reloaded.contains("방", "k1"));
        reloaded.remove_pending("방", "k1");
        assert!(!reloaded.contains("방", "k1"));
        assert!(reloaded.pending_for("방").is_empty());

        // A files.json written before pending entries existed still loads.
        fs::write(
            state_dir.path().join("files.json"),
            r#"{"rings":{"방":["key"]},"last_seen":{}}"#,
        )
        .unwrap();
        let legacy = FileRing::load(state_dir.path());
        assert!(legacy.contains("방", "key"));
        assert!(legacy.pending_for("방").is_empty());
    }

    #[test]
    fn file_ring_load_normalizes_a_pending_name_to_nfc() {
        let state_dir = TempDir::new().unwrap();
        let mut ring = FileRing::load(state_dir.path());
        let nfd_name: String = "느린.pdf".nfd().collect();
        ring.add_pending(
            "방",
            pending_entry("k1", &nfd_name, 1024, &now_local_string()),
        );
        ring.save(state_dir.path()).unwrap();

        let reloaded = FileRing::load(state_dir.path());

        let nfc_name: String = "느린.pdf".nfc().collect();
        assert_eq!(reloaded.pending_for("방")[0].name, nfc_name);
    }

    // -----------------------------------------------------------------
    // Message links

    fn index(entries: &[(&str, &str, &str)]) -> MessageIndex {
        let mut index = MessageIndex::default();
        for (name, id, time_raw) in entries {
            index.add(name, id, time_raw, true);
        }
        index
    }

    fn manifest_values(sync_root: &Path) -> Vec<serde_json::Value> {
        manifest_lines(sync_root)
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn message_index_links_only_exactly_one_candidate() {
        // One candidate links when the row's time matches it or the row has
        // no parseable time, NFD or NFC; a row time that contradicts it does
        // not link (a file older than the read window).
        let nfd: String = "보고서.hwp".nfd().collect();
        let one = index(&[(&nfd, "sha256:a", "오후 3:13")]);
        assert_eq!(one.link("보고서.hwp", None).as_deref(), Some("sha256:a"));
        assert_eq!(
            one.link("보고서.hwp", Some("not a time")).as_deref(),
            Some("sha256:a")
        );
        assert_eq!(
            one.link("보고서.hwp", Some("3:13 PM")).as_deref(),
            Some("sha256:a")
        );
        assert_eq!(one.link("보고서.hwp", Some("9:00 AM")), None);
        // Several are split by HH:MM, whatever the time format.
        let two = index(&[
            ("보고서.hwp", "sha256:a", "오후 3:13"),
            ("보고서.hwp", "sha256:b", "4:00 PM"),
        ]);
        assert_eq!(
            two.link("보고서.hwp", Some("3:13 PM")).as_deref(),
            Some("sha256:a")
        );
        assert_eq!(
            two.link("보고서.hwp", Some("16:00")).as_deref(),
            Some("sha256:b")
        );
        // No time, no match at that time, no candidate, or a tie: no link.
        assert_eq!(two.link("보고서.hwp", None), None);
        assert_eq!(two.link("보고서.hwp", Some("5:00 PM")), None);
        assert_eq!(two.link("계획서.pdf", Some("3:13 PM")), None);
        let tie = index(&[
            ("보고서.hwp", "sha256:a", "3:13 PM"),
            ("보고서.hwp", "sha256:b", "오후 3:13"),
        ]);
        assert_eq!(tie.link("보고서.hwp", Some("3:13 PM")), None);
        // A same-name, same-minute message with no envelope still makes a
        // tie: the filed one must not take the link by default.
        let mut unfiled_tie = index(&[("보고서.hwp", "sha256:a", "3:13 PM")]);
        unfiled_tie.add("보고서.hwp", "sha256:b", "3:13 PM", false);
        assert_eq!(unfiled_tie.link("보고서.hwp", Some("3:13 PM")), None);
        assert_eq!(unfiled_tie.link("보고서.hwp", None), None);
        // A sole candidate with no envelope is no link target.
        let mut unfiled = MessageIndex::default();
        unfiled.add("보고서.hwp", "sha256:a", "3:13 PM", false);
        assert_eq!(unfiled.link("보고서.hwp", Some("3:13 PM")), None);
        // One message naming the same file twice is still one candidate.
        let mut repeated = MessageIndex::default();
        let names = ["0".to_string(), "0".to_string()];
        repeated.add_message(&names, "sha256:a", "3:13 PM", true);
        assert_eq!(repeated.link("0", None).as_deref(), Some("sha256:a"));
        // The next bubble is a separate candidate even if its legacy
        // path and displayed time match the first bubble's exactly.
        repeated.add_message(&names, "sha256:a", "3:13 PM", true);
        assert_eq!(repeated.link("0", None), None);
        assert_eq!(repeated.link("0", Some("15:13")), None);
    }

    /// A file captured in the same pass as its message, by a
    /// press or by adoption, carries that message's envelope id.
    #[test]
    fn capture_room_links_pressed_and_adopted_files_to_their_message() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fs::write(downloads.path().join("계획서.pdf"), vec![b'x'; 2048]).unwrap();
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
            row(
                1,
                true,
                &["계획서.pdf", "Expiry : ~6/3/2027", "Size: 2.0KB"],
            ),
            row(2, false, &["3:13 PM"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows).with_save(0, "보고서.hwp", 1024);
        let mut ring = FileRing::load(state.path());
        let messages = index(&[
            ("보고서.hwp", "sha256:report", "오후 3:13"),
            ("계획서.pdf", "sha256:plan", "오후 3:13"),
        ]);

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &messages,
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed), (2, 0), "{report:?}");
        let lines = manifest_values(sync.path());
        assert_eq!(lines[0]["name"], "보고서.hwp");
        assert_eq!(lines[0]["message_id"], "sha256:report");
        assert_eq!(lines[1]["adopted"], true);
        assert_eq!(lines[1]["message_id"], "sha256:plan");
    }

    /// With no candidate, or two at the row's time, the line
    /// carries no `message_id` and is otherwise the line it always was.
    #[test]
    fn capture_room_writes_no_message_id_without_exactly_one_candidate() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "보고서.hwp", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
            row(
                1,
                true,
                &["계획서.pdf", "Expiry : ~6/3/2027", "Size: 2.0KB"],
            ),
            row(2, false, &["3:13 PM"]),
        ];
        let ui = FakeUi::new(downloads.path(), rows)
            .with_save(0, "보고서.hwp", 1024)
            .with_save(1, "계획서.pdf", 2048);
        let mut ring = FileRing::load(state.path());
        // 보고서.hwp has no candidate; 계획서.pdf has two in the row's minute.
        let messages = index(&[
            ("계획서.pdf", "sha256:a", "3:13 PM"),
            ("계획서.pdf", "sha256:b", "오후 3:13"),
        ]);

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &messages,
            &|| false,
            None,
        );

        assert_eq!((report.captured, report.failed), (2, 0), "{report:?}");
        let lines = manifest_values(sync.path());
        assert_eq!(lines.len(), 2);
        for line in &lines {
            let mut keys: Vec<&str> = line
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "captured_at",
                    "chat",
                    "expiry",
                    "name",
                    "room_slug",
                    "saved_path",
                    "schema",
                    "sender",
                    "size_bytes",
                    "size_label",
                    "time_raw"
                ]
            );
        }
    }

    /// A press whose file lands on a later cycle keeps the id
    /// resolved at press time, across a reload of `files.json` and with no
    /// read in memory when `reconcile_pending` promotes it.
    #[test]
    fn a_pending_press_keeps_its_message_id_until_reconcile_promotes_it() {
        let downloads = TempDir::new().unwrap();
        let sync = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let rows = vec![
            row(
                0,
                true,
                &["박다온", "느린.pdf", "Expiry : ~6/3/2027", "Size: 1.0KB"],
            ),
            row(1, false, &["3:13 PM"]),
        ];
        // Nothing lands within QUICK_ARRIVAL: the press is parked.
        let ui = FakeUi::new(downloads.path(), rows);
        let mut ring = FileRing::load(state_dir.path());
        let messages = index(&[("느린.pdf", "sha256:slow", "3:13 PM")]);

        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(downloads.path()),
            "방",
            "bang",
            sync.path(),
            today(),
            &messages,
            &|| false,
            None,
        );
        assert_eq!(report.pending, 1, "{report:?}");

        let mut next_cycle = FileRing::load(state_dir.path());
        assert_eq!(
            next_cycle.pending_for("방")[0].message_id.as_deref(),
            Some("sha256:slow")
        );
        fs::write(downloads.path().join("느린.pdf"), vec![b'x'; 1024]).unwrap();
        let reconciled = reconcile_pending(&mut next_cycle, downloads.path(), sync.path(), today());

        assert_eq!(reconciled.promoted, 1, "{:?}", reconciled.errors);
        assert_eq!(manifest_values(sync.path())[0]["message_id"], "sha256:slow");
    }

    /// A pending entry parked before `message_id` existed loads.
    #[test]
    fn file_ring_loads_a_pending_entry_without_message_id() {
        let state_dir = TempDir::new().unwrap();
        fs::write(
            state_dir.path().join("files.json"),
            r#"{"rings":{},"pending":{"방":[{"key":"k1","slug":"bang","sender":"박다온",
                "time_raw":"3:13 PM","name":"보고서.hwp","size_bytes":1024,"size_label":"1.0KB",
                "expiry":"2027-06-03","pressed_at":"2026-09-02T10:00:00+09:00"}]}}"#,
        )
        .unwrap();

        let ring = FileRing::load(state_dir.path());

        assert_eq!(ring.pending_for("방").len(), 1);
        assert_eq!(ring.pending_for("방")[0].key, "k1");
        assert_eq!(ring.pending_for("방")[0].message_id, None);
        // Nor the dialog fields, which a plain entry does not write back either.
        assert_eq!(ring.pending_for("방")[0].awaiting, None);
        assert_eq!(ring.pending_for("방")[0].dialog, None);
        ring.save(state_dir.path()).unwrap();
        let raw = fs::read_to_string(state_dir.path().join("files.json")).unwrap();
        assert!(
            !raw.contains("awaiting") && !raw.contains("dialog"),
            "{raw}"
        );
    }

    // -----------------------------------------------------------------
    // Native helper

    fn save_target(index: u32) -> FileRow {
        parse_rows(&[row(index, true, &["sample.pdf", "Size: 4 B"])])
            .pop()
            .unwrap()
    }

    #[cfg(unix)]
    fn fake_helper(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let binary = dir.join(name);
        fs::write(&binary, body).unwrap();
        let mut permissions = fs::metadata(&binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&binary, permissions).unwrap();
        binary
    }

    #[cfg(unix)]
    fn check_unusable_row(first: &str, problem: &str, refused: bool) {
        let temp = TempDir::new().unwrap();
        let downloads = temp.path().join("downloads");
        fs::create_dir(&downloads).unwrap();
        fs::write(temp.path().join("first"), format!("{first}\n")).unwrap();
        let binary = fake_helper(
            temp.path(),
            "row-driver",
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
  scroll-bottom) echo '{"ok":true}' ;;
  rows)
    echo list >> lists
    cat first
    echo '{"index":1,"texts":["next.pdf","Size: 4 B"],"has_save":true}' ;;
  press-save)
    cat >/dev/null
    echo "$3" >> requests
    if test "$3" = v2:0; then
      echo '{"error":"[SAVE_ROW_CHANGED] file row no longer matches"}'
      exit 1
    fi
    printf data > downloads/next.pdf
    echo '{"ok":true}' ;;
esac
"#,
        );
        let ui = AxHelperUi {
            binary,
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        };
        let mut cfg = files_config(&downloads);
        cfg.per_cycle_limit = 1;
        let report = capture_room(
            &ui,
            &mut FileRing::load(temp.path()),
            &cfg,
            "Garden",
            "garden",
            temp.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert!(!report.complete(), "{report:?}");
        assert_eq!((report.captured, report.pending), (1, 0), "{report:?}");
        assert!(
            report.errors.iter().any(|e| e.contains(problem)),
            "{report:?}"
        );
        let requests = fs::read_to_string(temp.path().join("requests")).unwrap();
        let lists = fs::read_to_string(temp.path().join("lists")).unwrap();
        assert_eq!(requests, if refused { "v2:0\nv2:1\n" } else { "v2:1\n" });
        assert_eq!(lists.lines().count(), if refused { 2 } else { 1 });
        let ring = FileRing::load(temp.path());
        assert!(ring.pending_for("Garden").is_empty() && ring.pending_aliases.is_empty());
        assert_eq!(ring.ring_len("Garden"), 1);
        assert_eq!((ring.receipts.len(), ring.claimed_paths.len()), (1, 1));
        let lines = manifest_lines(temp.path());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("next.pdf"));
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_save_row_is_reported_and_other_files_continue() {
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"buttons":["Save"],"has_save":false}"#,
            "incomplete",
            false,
        );
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"buttons":["Save"],"has_save":false,"complete":false}"#,
            "incomplete",
            false,
        );
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"buttons":["Save"],"has_save":true,"complete":false}"#,
            "incomplete",
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn multiple_save_buttons_are_reported_without_pressing_either() {
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"buttons":["Save","Save"],"has_save":true}"#,
            "multiple Save",
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn unknown_size_does_not_stop_the_next_file() {
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: ?"],"has_save":true}"#,
            "size",
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_refused_row_does_not_stop_the_next_file() {
        check_unusable_row(
            r#"{"index":0,"texts":["leaf.pdf","Size: 4 B"],"has_save":true}"#,
            "unchanged",
            true,
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_rechecks_the_file_and_reloads_only_the_original_targets() {
        for moving in [false, true] {
            let temp = TempDir::new().unwrap();
            let downloads = temp.path().join("downloads");
            fs::create_dir(&downloads).unwrap();
            if moving {
                fs::write(temp.path().join("moving"), "").unwrap();
            }
            let binary = fake_helper(
                temp.path(),
                "moving-driver",
                r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
  scroll-bottom) echo '{"ok":true}' ;;
  rows)
    echo list >> lists
    if test -e moving && test -e shifted-again; then
      echo '{"index":2,"texts":["sample.pdf","Size: 4 B"],"has_save":true}'
    elif test -e shifted; then
      echo '{"index":0,"texts":["other.pdf","Size: 4 B"],"has_save":true}'
      echo '{"index":1,"texts":["sample.pdf","Size: 4 B"],"has_save":true}'
    else
      echo '{"index":0,"texts":["sample.pdf","Size: 4 B"],"has_save":true}'
    fi ;;
  press-save)
    cat > expected
    if test -e shifted; then touch shifted-again; fi
    touch shifted
    if test "$3" = v2:0 || test -e moving; then
      echo '{"error":"[SAVE_ROW_CHANGED] file row no longer matches"}'
      exit 1
    fi
    echo "$3" >> presses
    printf data > downloads/sample.pdf
    echo '{"ok":true}' ;;
esac
"#,
            );
            let ui = AxHelperUi {
                binary,
                snapshot_dir: None,
                accept_nonfriend_warning: false,
            };
            let state_dir = temp.path().join("state");
            fs::create_dir(&state_dir).unwrap();
            let mut ring = FileRing::load(&state_dir);
            let report = capture_room(
                &ui,
                &mut ring,
                &files_config(&downloads),
                "Garden",
                "garden",
                temp.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            );
            let expected = fs::read(temp.path().join("expected")).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&expected).unwrap(),
                serde_json::json!({"name":"sample.pdf", "size_label":"4 B"})
            );
            let lists = fs::read_to_string(temp.path().join("lists")).unwrap();
            let presses = temp.path().join("presses");
            assert_eq!((report.failed, report.pending), (0, 0));
            if moving {
                assert_eq!(lists.lines().count(), 3);
                assert!(!presses.exists());
                assert!(!state_dir.join(RECEIPTS).exists());
                assert!(manifest_lines(temp.path()).is_empty());
                for current in [&ring, &FileRing::load(&state_dir)] {
                    assert!(current.read_error.is_none());
                    assert!(current.pending_for("Garden").is_empty());
                    assert!(current.pending_aliases.is_empty());
                    assert!(current.receipts.is_empty());
                    assert!(current.claimed_paths.is_empty() && current.claimed_files.is_empty());
                    assert_eq!(current.ring_len("Garden"), 0);
                }
                assert_eq!(report.captured, 0);
                assert!(report
                    .errors
                    .iter()
                    .any(|err| err.contains("kept changing")));
            } else {
                assert_eq!(lists.lines().count(), 2);
                assert_eq!(fs::read_to_string(presses).unwrap(), "v2:1\n");
                assert_eq!(report.captured, 1, "{report:?}");
                assert_eq!(manifest_lines(temp.path()).len(), 1);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_legacy_driver_cannot_press_by_numeric_index() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "legacy-driver",
            r#"#!/bin/sh
case "$1" in
  scroll-bottom) echo '{"ok":true}' ;;
  rows)
    echo '{"index":4,"texts":["one.pdf","Size: 4 B"],"has_save":true}'
    echo '{"index":5,"texts":["two.pdf","Size: 4 B"],"has_save":true}' ;;
  press-save)
    cat > /dev/null
    echo "$3" >> "$0.attempts"
    case "$3" in
      *[!0-9]*) echo '{"error":"press-save needs a window title and a row index"}'; exit 1 ;;
      *) touch "$0.pressed"; echo '{"ok":true}' ;;
    esac ;;
esac
"#,
        );
        let ui = AxHelperUi {
            binary: binary.clone(),
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        };
        let mut ring = FileRing::default();
        let report = capture_room(
            &ui,
            &mut ring,
            &files_config(temp.path()),
            "Garden",
            "garden",
            temp.path(),
            today(),
            &MessageIndex::default(),
            &|| false,
            None,
        );
        assert_eq!(report.failed, 1);
        assert!(!report.keep_windows && !report.complete());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.starts_with(OUTDATED_DRIVER)
                    && error.contains("Update the driver"))
        );
        assert_eq!(
            fs::read_to_string(binary.with_extension("attempts")).unwrap(),
            "v2:4\n"
        );
        assert!(!binary.with_extension("pressed").exists());
        assert!(ring.pending_for("Garden").is_empty());
        assert!(ring.receipts.is_empty() && ring.claimed_paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ax_helper_invokes_one_subcommand_per_operation() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "fake-axhelper",
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  rows)
    printf '{"index":0,"texts":[" 박다온 ","","보고서.hwp"],"buttons":["Save","Save As"],"has_save":true,"image":false}\n'
    printf 'not json at all\n'
    printf '{"index":1,"texts":["3:13 PM"],"buttons":[],"has_save":false,"image":true}\n'
    ;;
  *)
    printf '{"ok":true}\n'
    ;;
esac
"#,
        );
        let ui = AxHelperUi {
            binary: binary.clone(),
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        };

        let rows = ui.list_rows("가을 텃밭 가꾸기").unwrap();
        assert_eq!(
            rows,
            vec![
                RowSnapshot {
                    index: 0,
                    native_sender: None,
                    save_error: None,
                    texts: vec!["박다온".to_string(), "보고서.hwp".to_string()],
                    has_save: true,
                },
                RowSnapshot {
                    index: 1,
                    native_sender: None,
                    save_error: None,
                    texts: vec!["3:13 PM".to_string()],
                    has_save: false,
                },
            ]
        );
        ui.scroll_to_bottom("방").unwrap();
        ui.press_save("방", &save_target(7)).unwrap();
        ui.close_window("방").unwrap();

        let args = fs::read_to_string(binary.with_extension("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "rows 가을 텃밭 가꾸기",
                "scroll-bottom 방",
                "press-save 방 v2:7",
                "close 방",
            ]
        );
    }

    /// The window number `open` returns goes to that room's later commands
    /// only, until its next successful `open`.
    #[cfg(unix)]
    #[test]
    fn a_rooms_commands_carry_the_window_its_open_named() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "fake-axhelper",
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
if [ "$1" = open ] && [ -e "$0.refused" ]; then
  printf '{"error":"[REFUSED] the row moved"}\n'
  exit 1
elif [ "$1" = open ] && [ -e "$0.named" ]; then
  printf '{"ok":true,"window":42}\n'
else
  printf '{"ok":true}\n'
fi
"#,
        );
        let named = temp.path().join("fake-axhelper.named");
        let run = |args: &[&str]| run_driver(&binary, args, HELPER_TIMEOUT).unwrap();
        let ui = AxHelperUi {
            binary: binary.clone(),
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        };

        fs::write(&named, "").unwrap();
        run(&["open", "Alpha Kim, Beta Lee"]);
        run(&["read", "Alpha Kim, Beta Lee", "--limit", "5"]);
        ui.scroll_to_bottom("Alpha Kim, Beta Lee").unwrap();
        ui.scroll_to_bottom("Beta Lee").unwrap();
        run(&["send", "Alpha Kim, Beta Lee"]);
        let refused = temp.path().join("fake-axhelper.refused");
        fs::write(&refused, "").unwrap();
        run_driver(&binary, &["open", "Alpha Kim, Beta Lee"], HELPER_TIMEOUT).unwrap_err();
        ui.close_window("Alpha Kim, Beta Lee").unwrap();
        fs::remove_file(&refused).unwrap();
        fs::remove_file(&named).unwrap();
        run(&["open", "Alpha Kim, Beta Lee"]);
        ui.close_window("Alpha Kim, Beta Lee").unwrap();

        let args = fs::read_to_string(binary.with_extension("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "open Alpha Kim, Beta Lee",
                "read Alpha Kim, Beta Lee --limit 5 --window 42",
                "scroll-bottom Alpha Kim, Beta Lee --window 42",
                "scroll-bottom Beta Lee",
                "send Alpha Kim, Beta Lee",
                "open Alpha Kim, Beta Lee",
                "close Alpha Kim, Beta Lee --window 42",
                "open Alpha Kim, Beta Lee",
                "close Alpha Kim, Beta Lee",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn ax_helper_surfaces_the_helpers_json_error() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "failing-axhelper",
            "#!/bin/sh\nprintf '{\"error\":\"row 3 is gone\"}\\n'\nexit 1\n",
        );
        let ui = AxHelperUi {
            binary,
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        };
        let err = ui.press_save("방", &save_target(3)).unwrap_err();
        assert!(err.contains("press-save"), "{err}");
        assert!(err.contains("row 3 is gone"), "{err}");
    }

    /// `press-save` passes `--snapshot-dir` and reads the dialog the
    /// driver reports; a plain `{"ok":true}` is no dialog.
    #[cfg(unix)]
    #[test]
    fn ax_helper_reads_a_save_dialog_and_passes_the_snapshot_dir() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "dialog-driver",
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
[ "$3" = v2:1 ] && printf '{"ok":true}\n' && exit 0
printf '{"ok":true,"dialog":{"owner":"sheet","role":"AXSheet","subrole":null,"titled":false,"texts":["Download a file from someone who is not a friend?"],"buttons":["Download","Cancel"]},"snapshot":"/s/dialog-1.json"}\n'
"#,
        );
        let snapshots = temp.path().join("snapshots");
        let ui = AxHelperUi {
            binary: binary.clone(),
            snapshot_dir: Some(snapshots.clone()),
            accept_nonfriend_warning: false,
        };

        assert_eq!(
            ui.press_save("방", &save_target(0)).unwrap(),
            PressReply {
                dialog: Some(test_dialog()),
                observed: None,
                snapshot: Some("/s/dialog-1.json".to_string()),
                confirmed: None,
            }
        );
        assert_eq!(
            ui.press_save("방", &save_target(1)).unwrap(),
            PressReply::default()
        );
        let args = fs::read_to_string(binary.with_extension("args")).unwrap();
        assert_eq!(
            args.lines().next().unwrap(),
            format!("press-save 방 v2:0 --snapshot-dir {}", snapshots.display())
        );
    }

    /// `--accept-nonfriend-warning` is passed only with
    /// `files.accept_nonfriend_warning` on, and `confirmed` is read back.
    #[cfg(unix)]
    #[test]
    fn ax_helper_passes_the_acceptance_flag_only_when_it_is_on() {
        let temp = TempDir::new().unwrap();
        let binary = fake_helper(
            temp.path(),
            "accepting-driver",
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
printf '{"ok":true,"dialog":{"owner":"sheet","role":"AXSheet","texts":[],"buttons":["Cancel","OK"]},"confirmed":true}\n'
"#,
        );
        for on in [true, false] {
            let ui = AxHelperUi {
                binary: binary.clone(),
                snapshot_dir: None,
                accept_nonfriend_warning: on,
            };
            assert_eq!(
                ui.press_save("방", &save_target(0)).unwrap().confirmed,
                Some(true)
            );
        }
        let args = fs::read_to_string(binary.with_extension("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "press-save 방 v2:0 --accept-nonfriend-warning",
                "press-save 방 v2:0"
            ]
        );
    }

    #[test]
    fn missing_driver_disables_every_driver_alias() {
        for alias in [
            "auto",
            "",
            DRIVER_NAME,
            LEGACY_DRIVER_NAME,
            "maru-kakao-driver",
        ] {
            let cfg = FilesConfig {
                helper: alias.into(),
                ..FilesConfig::default()
            };
            match resolve_file_backend(&cfg, None) {
                FileUiBackend::Disabled(reason) => {
                    assert!(
                        reason.contains("no agent-kakao-driver binary found"),
                        "{reason}"
                    );
                    assert!(
                        reason.contains("no Save presses or window closes"),
                        "{reason}"
                    );
                }
                FileUiBackend::AxHelper(_) => panic!("no driver may not select a file UI"),
            }
        }
        let cfg = FilesConfig::default();
        assert!(matches!(
            resolve_file_backend(&cfg, Some(PathBuf::from("driver"))),
            FileUiBackend::AxHelper(_)
        ));
    }

    #[test]
    fn system_events_never_presses_save_or_closes_a_window() {
        struct NeverRun;
        impl crate::kakao_window::ScriptRunner for NeverRun {
            fn run_osascript(&self, _script: &str) -> Result<String, String> {
                panic!("unsupported file actions must not run AppleScript");
            }
        }
        let ui = SystemEventsUi { runner: &NeverRun };
        assert!(ui
            .press_save("room", &save_target(0))
            .unwrap_err()
            .contains("disabled"));
        assert!(ui.close_window("room").unwrap_err().contains("disabled"));
        let cfg = FilesConfig {
            helper: "system-events".into(),
            ..FilesConfig::default()
        };
        assert!(matches!(
            resolve_file_backend(&cfg, Some(PathBuf::from("driver"))),
            FileUiBackend::Disabled(_)
        ));
    }

    #[test]
    fn resolve_ax_helper_honors_system_events_and_reports_unknown_values() {
        let system = FilesConfig {
            helper: "system-events".to_string(),
            ..FilesConfig::default()
        };
        assert!(matches!(
            resolve_ax_helper(&system),
            FileUiBackend::Disabled(_)
        ));

        let bogus = FilesConfig {
            helper: "applescript".to_string(),
            ..FilesConfig::default()
        };
        match resolve_ax_helper(&bogus) {
            FileUiBackend::Disabled(warning) => {
                assert!(warning.contains("applescript"), "{warning}");
            }
            _ => panic!("an unknown files.helper must disable the file pass with a warning"),
        }
    }

    /// The driver in use must have `status`, so a legacy `axhelper` is
    /// never picked up, alone or next to the current driver.
    #[cfg(unix)]
    #[test]
    fn driver_lookup_finds_only_the_current_name() {
        let temp = TempDir::new().unwrap();
        let legacy_dir = temp.path().join("legacy");
        let both_dir = temp.path().join("both");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&both_dir).unwrap();
        fake_helper(&legacy_dir, LEGACY_DRIVER_NAME, "#!/bin/sh\nexit 0\n");
        fake_helper(&both_dir, LEGACY_DRIVER_NAME, "#!/bin/sh\nexit 0\n");

        assert_eq!(find_driver(std::slice::from_ref(&legacy_dir)), None);
        assert_eq!(driver_path(), None);

        fake_helper(&both_dir, DRIVER_NAME, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            find_driver(&[legacy_dir.clone(), both_dir.clone()]),
            Some(both_dir.join(DRIVER_NAME))
        );
    }

    #[test]
    fn files_helper_accepts_current_and_legacy_driver_names() {
        for alias in [
            "auto",
            "",
            DRIVER_NAME,
            LEGACY_DRIVER_NAME,
            "maru-kakao-driver",
        ] {
            let cfg = FilesConfig {
                helper: alias.to_string(),
                ..FilesConfig::default()
            };
            let FileUiBackend::Disabled(warning) = resolve_ax_helper(&cfg) else {
                panic!("unit tests must not resolve an installed driver");
            };
            assert!(
                warning.contains(&format!("no {DRIVER_NAME} binary found")),
                "{alias:?}: {warning}"
            );
        }
    }

    /// A ring that was seeded but could not be saved is not an
    /// unreadable manifest.
    #[test]
    fn a_failed_ring_save_is_not_reported_as_an_unreadable_manifest() {
        let (sync, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let downloads = tempfile::tempdir().unwrap();
        let ui = FakeUi::new(downloads.path(), Vec::new());
        let cfg = files_config(downloads.path());
        let run = |ring: &mut FileRing| {
            capture_room(
                &ui,
                ring,
                &cfg,
                "Room A",
                "a-1",
                sync.path(),
                today(),
                &MessageIndex::default(),
                &|| false,
                None,
            )
        };
        std::fs::write(state.path().join("files.json"), r#"{"rings":{}}"#).unwrap();
        let mut ring = FileRing::load(state.path());
        // A directory in the file's place fails the replace.
        std::fs::remove_file(state.path().join("files.json")).unwrap();
        std::fs::create_dir(state.path().join("files.json")).unwrap();
        let report = run(&mut ring);
        assert_eq!(report.deferred, None);
        assert!(report.state_unsaved.is_some(), "{:?}", report.errors);
        // The next room goes on with the seeded ring.
        let report = run(&mut ring);
        assert_eq!((report.deferred, report.state_unsaved), (None, None));
    }

    #[test]
    fn recent_files_lists_pending_first_and_skips_bad_lines() {
        let (sync, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_eq!(recent_files(sync.path(), state.path(), 50), Ok(Vec::new()));
        std::fs::create_dir(sync.path().join("media")).unwrap();
        let mut lines = String::from("not json\n");
        for n in 0..60 {
            let line = serde_json::json!({
                "schema": MANIFEST_SCHEMA, "chat": "Room A", "room_slug": "a-1",
                "sender": "Alice", "name": format!("{n}.pdf"), "size_label": "1 KB",
                "size_bytes": 1024, "expiry": null, "time_raw": null,
                "saved_path": "/private/secret/x.pdf",
                "captured_at": format!("2026-12-01T03:{n:02}:00+09:00"),
                "message_id": (n % 2 == 0).then_some("m"),
            });
            lines.push_str(&format!("{line}\n{{\n"));
        }
        std::fs::write(sync.path().join("media/captured.jsonl"), lines).unwrap();
        let entry = |key: &str, awaiting: Option<&str>| {
            serde_json::json!({
                "key": key, "slug": "a-1", "sender": null, "time_raw": null,
                "name": format!("{key}.zip"), "size_bytes": 1, "size_label": "1 B",
                "expiry": null, "pressed_at": format!("2026-12-02T0{key}:00:00+09:00"),
                "awaiting": awaiting,
            })
        };
        let ring = serde_json::json!({"rings": {}, "seeded": true, "pending": {"Room A": [
            entry("1", None),
            entry("2", Some(AWAITING_CONFIRMATION)),
            entry("3", Some(AWAITING_PRESS_UNKNOWN)),
        ]}});
        std::fs::write(state.path().join("files.json"), ring.to_string()).unwrap();
        let rows = recent_files(sync.path(), state.path(), 50).unwrap();
        assert_eq!(rows.len(), 50);
        let states: Vec<_> = rows[..4].iter().map(|row| row.state).collect();
        assert_eq!(states, ["unknown", "awaiting", "downloading", "captured"]);
        assert_eq!((rows[3].name.as_str(), rows[3].linked), ("59.pdf", false));
        assert_eq!((rows[49].name.as_str(), rows[4].linked), ("13.pdf", true));
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains("secret"), "no path leaves the relay");

        // Pending files must not vanish without a word.
        std::fs::write(state.path().join("files.json"), "{").unwrap();
        let err = recent_files(sync.path(), state.path(), 50).unwrap_err();
        assert!(err.contains("files.json"), "{err}");
        std::fs::remove_file(state.path().join("files.json")).unwrap();

        let manifest = sync.path().join("media/captured.jsonl");
        std::fs::remove_file(&manifest).unwrap();
        std::fs::create_dir(&manifest).unwrap();
        let err = recent_files(sync.path(), state.path(), 50).unwrap_err();
        assert!(err.contains("media/ under the sync root"), "{err}");
    }
}
